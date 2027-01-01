//! A transaction: its rows, locks and schema changes, and how they are committed or undone.

use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::io::{BufReader, Read};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use dovetail_common::{DovetailError, Lsn, Result, TableId, TxnId, Value};
use dovetail_storage::{decode_i64_key, encode_i64_key, encode_row, rewrite_row_mvcc, row_xmin_xmax, BTree, LeafHint};
use dovetail_txn::lock_manager::{lock_block, note_blocker, take_blocker, Blocker, LockKind, LockedBlock};
use dovetail_txn::{OldRows, Snapshot, Timestamp, VisibilityGuard};
use dovetail_sql::RowLock;
use dovetail_wal::WalRecord;

use crate::arena::Arena;
use crate::catalog::{self, Catalog, TableEntry, TableState, CATALOG_TABLE, GONE};
use crate::deferred::{Deferred, DeferredMark};
use crate::fx::FxHashMap;
use crate::json_index::{JsonIndex, JsonIndexKind};
use crate::waits::{lock_timeout, Wanted};
use crate::Database;

pub(crate) type Key = [u8; 8];

/// Rows in one record of the log.
const LOG_CHUNK: usize = 4096;
/// The same if they come from a file.
const FILE_CHUNK: usize = 1024;

/// What a write found in its way.
#[derive(Debug, PartialEq)]
pub(crate) enum Put {
    /// With the numbers of the indexes of `DEFERRABLE` constraints in which another row has the same key.
    Done(Vec<usize>),
    /// Another row has the same key: the number of the unique index, `None` for the key of the table,
    /// and the key of that row.
    Conflict { index: Option<usize>, row: Key },
}

/// Old versions of rows on a page that no one else can read yet.
#[derive(Default)]
struct Pending {
    keys: Vec<Key>,
    xmins: Vec<TxnId>,
    ends: Vec<usize>,
    rows: Vec<u8>,
}

enum Undo {
    /// Rows were inserted: `count` neighbours up to `key`, more than one only in a table without lists.
    Delete { table: TableId, key: Key, count: u32 },
    Restore { table: TableId, key: Key, row: Arc<[u8]>, in_version_store: bool },
    /// The rows before are the last `count` ones that the runs of the version store have for the table.
    RestoreFromRun { table: TableId, count: u32 },
    /// The catalog before a statement changed it, and the definitions of tables with changed rows.
    Schema { catalog: Option<Arc<Catalog>>, tables: Vec<(TableId, Arc<TableEntry>)> },
}

/// A change as it stands in the arena before the row.
#[derive(Clone, Copy)]
struct Logged {
    table: TableId,
    key: Key,
    /// The length of the row, or [`IS_DELETE`].
    len: u32,
}

const IS_DELETE: u32 = u32::MAX;

impl Logged {
    /// The most bytes of a head.
    const HEAD: usize = 17;
    /// The length of a short one.
    const SHORT: usize = 4;

    /// Writes the head and returns its length. Most rows follow the one before closely, `previous`, if this is
    /// known: then it is 0, the distance, and the length. Else it is 1, the table, the length and the key.
    #[inline]
    fn write(self, previous: Option<(TableId, Key)>, head: &mut [u8; Logged::HEAD]) -> usize {
        let short_len = if self.len == IS_DELETE { Some(u16::MAX) } else { u16::try_from(self.len).ok().filter(|len| *len != u16::MAX) };
        if let (Some((table, key)), Some(len)) = (previous, short_len) {
            let distance = u64::from_be_bytes(self.key).wrapping_sub(u64::from_be_bytes(key));
            if table == self.table && distance < 256 {
                let [low, high] = len.to_le_bytes();
                head[..Logged::SHORT].copy_from_slice(&[0, distance as u8, low, high]);
                return Logged::SHORT;
            }
        }
        head[0] = 1;
        head[1..5].copy_from_slice(&self.table.to_le_bytes());
        head[5..9].copy_from_slice(&self.len.to_le_bytes());
        head[9..].copy_from_slice(&self.key);
        Logged::HEAD
    }

    /// Reads what [`Logged::write`] has written. `self` is the change before, or anything if this is the first.
    #[inline]
    fn read_next(&mut self, input: &mut impl Read) -> std::io::Result<()> {
        let mut short = [0; Logged::SHORT];
        input.read_exact(&mut short)?;
        let [kind, distance, low, high] = short;
        if kind == 0 {
            self.key = u64::from_be_bytes(self.key).wrapping_add(distance as u64).to_be_bytes();
            let len = u16::from_le_bytes([low, high]);
            self.len = if len == u16::MAX { IS_DELETE } else { len as u32 };
            return Ok(());
        }
        let mut rest = [0; Logged::HEAD - Logged::SHORT];
        input.read_exact(&mut rest)?;
        let [t3, l0, l1, l2, l3, key @ ..] = rest;
        *self = Logged { table: u32::from_le_bytes([distance, low, high, t3]), key, len: u32::from_le_bytes([l0, l1, l2, l3]) };
        Ok(())
    }

    fn size(self) -> usize {
        if self.len == IS_DELETE { 0 } else { self.len as usize }
    }
}

/// The creator of the last rows that were changed by key. The transaction saw it as committed, and later
/// snapshots do so too, so that nobody has to be asked again.
#[derive(Clone, Copy)]
struct Settled {
    xmin: TxnId,
    commit_ts: Timestamp,
    read_ts: Timestamp,
    /// How many rows in a row it has created.
    times: u32,
}

impl Settled {
    /// Asking after all means finding the row twice, so that this is only for rows that have one creator.
    const MIN_TIMES: u32 = 4;
}

/// The locks of a transaction. Neighbours that are locked after each other share an entry.
#[derive(Default)]
struct Locks {
    blocks: Vec<LockedBlock>,
}

/// How many entries there were, and the keys in the last one.
#[derive(Clone, Copy)]
struct LockMark {
    blocks: usize,
    keys: u64,
}

impl Locks {
    /// The transaction must not have had the lock before.
    fn push(&mut self, table: TableId, key: Key) {
        let (block, bit) = lock_block(key);
        match self.blocks.last_mut() {
            Some(last) if last.table == table && last.block == block => last.keys |= bit,
            _ => self.blocks.push(LockedBlock { table, block, keys: bit }),
        }
    }

    /// [`Self::push`] for some keys of a block.
    fn push_block(&mut self, new: LockedBlock) {
        match self.blocks.last_mut() {
            _ if new.keys == 0 => {}
            Some(last) if last.table == new.table && last.block == new.block => last.keys |= new.keys,
            _ => self.blocks.push(new),
        }
    }

    /// Forgets a lock that was added a short time ago.
    fn forget(&mut self, table: TableId, key: Key) {
        let (block, bit) = lock_block(key);
        if let Some(found) = self.blocks.iter_mut().rfind(|b| b.table == table && b.block == block) {
            found.keys &= !bit;
        }
    }

    fn mark(&self) -> LockMark {
        LockMark { blocks: self.blocks.len(), keys: self.blocks.last().map_or(0, |last| last.keys) }
    }

    /// Takes out what was added after `mark`.
    fn since(&mut self, mark: LockMark) -> Vec<LockedBlock> {
        let mut added = self.blocks.split_off(mark.blocks.min(self.blocks.len()));
        if let Some(last) = self.blocks.last_mut() {
            if last.keys != mark.keys {
                added.push(LockedBlock { keys: last.keys & !mark.keys, ..*last });
                last.keys = mark.keys;
            }
        }
        added
    }
}

/// A change for GIN and full-text indexes, which are cheaper to change for many rows at once.
struct Delta {
    table: TableId,
    key: Key,
    old: Option<Vec<u8>>,
    new: Option<Vec<u8>>,
    /// The place of the change in the undo log.
    undo: usize,
}

struct Written {
    entry: Arc<TableEntry>,
    /// Rows added minus rows deleted.
    added: i64,
    /// Where [`Tx::rewrite`] was last,
    hint: LeafHint,
    /// with which key,
    last: Key,
    /// and how many times in a row the key was higher than the one before.
    ascending: usize,
}

/// What [`Tx::rewrite`] does with a row.
pub(crate) enum Rewrite {
    Nothing,
    Delete,
    /// Replaces it by the encoded row that was written to the buffer.
    Update,
}

/// Rows changed in the order of their keys, from which on their old versions are kept together.
const MIN_RUN: usize = 64;

/// A point that a transaction can go back to.
#[derive(Clone, Copy)]
pub(crate) struct Mark {
    undo: usize,
    /// The number of rows in the last entry of the undo log, if it has a number.
    rows_in_last: u32,
    logged: usize,
    arena: u64,
    locks: LockMark,
    deferred: DeferredMark,
}

pub(crate) struct Tx {
    /// What is done at the end of the transaction.
    pub deferred: Deferred,
    pub snapshot: Snapshot,
    /// How long to wait for the locks of others.
    pub lock_wait: Duration,
    /// The committed catalog when the transaction began.
    pub begun_with: Arc<Catalog>,
    /// The catalog of the transaction, if it has changed the schema.
    pub catalog: Option<Arc<Catalog>>,
    tables: FxHashMap<TableId, Written>,
    locks: Locks,
    lock_shards: u64,
    undo: Vec<Undo>,
    /// How many changes are in the arena.
    logged: usize,
    /// The last of them, if nothing was undone since.
    last_logged: Option<(TableId, Key)>,
    arena: Arena,
    savepoints: Vec<(String, Mark)>,
    deltas: Vec<Delta>,
    /// About the bytes of all rows that were added to them since they were empty.
    delta_bytes: usize,
    /// Changes before this place in the undo log are in all indexes.
    indexed_to: usize,
    changing: Vec<Arc<TableState>>,
    has_schema_lock: bool,
    has_written: bool,
    /// Every snapshot, also of the future, sees what was committed before this time. 0 if not asked yet.
    seen_by_all: Timestamp,
    settled: Option<Settled>,
    row: Vec<u8>,
    /// Rows that must stay because rows of this transaction refer to them.
    shares: Vec<RowBlock>,
    /// Rows that it has locked with `FOR UPDATE`.
    exclusive: Vec<RowBlock>,
    /// The tables that a serializable transaction has read.
    pub reads: FxHashMap<TableId, Arc<TableState>>,
    pub is_serializable: bool,
}

/// Locks that a running query has taken for its transaction.
#[derive(Default)]
pub(crate) struct Held {
    /// The tables that the transaction may change.
    pub tables: Vec<TableId>,
    pub locks: Vec<(TableId, Key)>,
    pub shards: u64,
    pub shares: Vec<RowBlock>,
    pub exclusive: Vec<RowBlock>,
}

impl Held {
    /// Locks a row for the transaction of `snapshot`. Fails if somebody else has locked it or has changed it
    /// since the snapshot; only in the first case there is a [`Blocker`].
    pub fn lock(&mut self, db: &Database, entry: &TableEntry, key: Key, snapshot: Snapshot, lock: RowLock) -> Result<()> {
        let (row, id) = ((entry.table_id(), key), snapshot.txn_id);
        if lock == RowLock::KeyShare {
            if db.shares.add(block_of(row), id) != 0 {
                self.shares.push(block_of(row));
            }
            if let Some(holder) = db.exclusive.find(row.0, key, |other| other != id) {
                let (block, keys) = lock_block(key);
                note_blocker(Blocker { table: row.0, block, keys, holder, kind: LockKind::Row });
                return Err(conflict());
            }
            // Others may change the row, but not delete it.
            let is_deleted = entry.tree.get_with(&key, |bytes| !is_live(bytes))?;
            if is_deleted == Some(false) {
                return Ok(());
            }
            if let Some(holder) = db.lock_mgr.holder(row.0, lock_block(key).0, lock_block(key).1, id) {
                let (block, keys) = lock_block(key);
                note_blocker(Blocker { table: row.0, block, keys, holder, kind: LockKind::Row });
            }
            return Err(conflict());
        }
        let new = db.lock_mgr.try_lock_8(row.0, key, id)?;
        if lock == RowLock::Update {
            let is_new = db.exclusive.add(block_of(row), id) != 0;
            if let Some(holder) = db.shares.find(row.0, key, |other| other != id) {
                if is_new {
                    db.exclusive.remove(block_of(row), id);
                }
                if new.is_some() {
                    db.lock_mgr.unlock_one_8(row.0, key, id);
                }
                note_blocker(Blocker { table: row.0, block: u64::from_be_bytes(key), keys: 0, holder, kind: LockKind::Share });
                return Err(conflict());
            }
            if is_new {
                self.exclusive.push(block_of(row));
            }
        }
        if let Some(shard) = new {
            self.locks.push(row);
            self.shards |= 1 << shard;
        }
        let vis = db.txn_mgr.visibility_guard();
        let is_changed = entry.tree.get_with(&key, |bytes| {
            row_xmin_xmax(bytes).is_some_and(|(xmin, xmax)| {
                vis.has_write_conflict(xmin, &snapshot) || (xmax != 0 && vis.has_write_conflict(xmax, &snapshot))
            })
        })?;
        if is_changed == Some(false) { Ok(()) } else { Err(conflict()) }
    }
}

/// Some rows of a table: the block of their keys and their bits in it, see [`lock_block`].
pub(crate) type RowBlock = (TableId, u64, u64);

fn block_of((table, key): (TableId, Key)) -> RowBlock {
    let (block, bit) = lock_block(key);
    (table, block, bit)
}

/// The transactions that rely on rows of a block, with these rows. Mostly there is only one.
struct Owners {
    first: (TxnId, u64),
    others: Vec<(TxnId, u64)>,
}

/// Which open transactions rely on which rows.
#[derive(Default)]
pub(crate) struct Shares([Mutex<FxHashMap<(TableId, u64), Owners>>; 32]);

impl Shares {
    fn shard(&self, table: TableId, block: u64) -> MutexGuard<'_, FxHashMap<(TableId, u64), Owners>> {
        self.0[(block ^ table as u64) as usize % self.0.len()].lock().unwrap()
    }

    /// The first owner of a row that `is_wanted`.
    pub fn find(&self, table: TableId, key: Key, is_wanted: impl Fn(TxnId) -> bool) -> Option<TxnId> {
        let (block, bit) = lock_block(key);
        let shard = self.shard(table, block);
        let owners = shard.get(&(table, block))?;
        std::iter::once(&owners.first).chain(&owners.others).find(|(id, keys)| keys & bit != 0 && is_wanted(*id)).map(|(id, _)| *id)
    }

    /// If no transaction relies on any row.
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|shard| shard.lock().unwrap().is_empty())
    }

    /// Returns those of `keys` that `owner` did not have before.
    pub fn add(&self, (table, block, keys): RowBlock, owner: TxnId) -> u64 {
        match self.shard(table, block).entry((table, block)) {
            Entry::Vacant(e) => {
                e.insert(Owners { first: (owner, keys), others: vec![] });
                keys
            }
            Entry::Occupied(mut e) => {
                let Owners { first, others } = e.get_mut();
                match std::iter::once(first).chain(others.iter_mut()).find(|(id, _)| *id == owner) {
                    Some((_, held)) => {
                        let new = keys & !*held;
                        *held |= keys;
                        new
                    }
                    None => {
                        others.push((owner, keys));
                        keys
                    }
                }
            }
        }
    }

    fn remove(&self, (table, block, keys): RowBlock, owner: TxnId) {
        if let Entry::Occupied(mut e) = self.shard(table, block).entry((table, block)) {
            let Owners { first, others } = e.get_mut();
            std::iter::once(&mut *first).chain(others.iter_mut()).filter(|(id, _)| *id == owner).for_each(|(_, held)| *held &= !keys);
            others.retain(|(_, held)| *held != 0);
            if first.1 == 0 {
                match others.pop() {
                    Some(next) => *first = next,
                    None => drop(e.remove()),
                }
            }
        }
    }
}

pub(crate) fn conflict() -> DovetailError {
    DovetailError::sql("40001", "could not serialize access due to concurrent update")
}

fn is_live(row: &[u8]) -> bool {
    row_xmin_xmax(row).map_or(true, |(_, xmax)| xmax == 0)
}

fn is_list(index: &JsonIndex) -> bool {
    matches!(index.kind, JsonIndexKind::Gin | JsonIndexKind::Fts)
}

impl Tx {
    pub fn begin(db: &Database) -> Tx {
        let (begun_with, snapshot) = db.begin_view();
        Tx {
            deferred: Deferred::default(),
            snapshot,
            lock_wait: db.lock_wait,
            begun_with,
            catalog: None,
            tables: FxHashMap::default(),
            locks: Locks::default(),
            lock_shards: 0,
            undo: vec![],
            logged: 0,
            last_logged: None,
            arena: Arena::default(),
            savepoints: vec![],
            deltas: vec![],
            delta_bytes: 0,
            indexed_to: 0,
            changing: vec![],
            has_schema_lock: false,
            has_written: false,
            seen_by_all: 0,
            settled: None,
            row: vec![],
            shares: vec![],
            exclusive: vec![],
            reads: FxHashMap::default(),
            is_serializable: false,
        }
    }

    /// Lets the transaction see what others have committed until now.
    pub fn renew(&mut self, db: &Database) {
        // Every commit gets a new timestamp.
        if db.txn_mgr.current_commit_ts() != self.snapshot.read_ts {
            (self.begun_with, self.snapshot) = db.renewed_view(self.id());
        }
    }

    pub fn id(&self) -> TxnId {
        self.snapshot.txn_id
    }

    pub fn has_written(&self) -> bool {
        self.has_written
    }

    /// To be called before the first change of a page.
    fn start_writing(&mut self, db: &Database) -> Result<()> {
        if !self.has_written {
            db.ensure_writable()?;
            db.begin_write_txn();
            self.has_written = true;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Tables and schema
    // -----------------------------------------------------------------------------------------

    /// Must come before the first change of a row. Fails with [`DovetailError::StalePlan`] if the
    /// table is not the committed one anymore.
    pub fn write_to(&mut self, db: &Database, entry: &Arc<TableEntry>) -> Result<()> {
        if self.tables.get(&entry.table_id()).is_some_and(|t| t.entry.definition == entry.definition) {
            return Ok(());
        }
        db.ensure_writable()?;
        if let Some(holder) = db.enter_table(entry, self.id())? {
            return Err(self.refused(entry.table_id(), LockKind::Table, holder));
        }
        match self.tables.entry(entry.table_id()) {
            // Counted already.
            Entry::Occupied(_) => {
                entry.state.writers.fetch_sub(1, Ordering::SeqCst);
                return Err(conflict());
            }
            Entry::Vacant(e) => e.insert(Written { entry: entry.clone(), added: 0, hint: LeafHint::default(), last: [0; 8], ascending: 0 }),
        };
        self.start_writing(db)
    }

    /// The error for something that `holder` has. Whoever runs the statement undoes it and waits, see
    /// [`crate::connection::Client::writing`]. Here others could wait for what the statement has already.
    fn refused(&self, table: TableId, kind: LockKind, holder: TxnId) -> DovetailError {
        if self.lock_wait.is_zero() {
            return lock_timeout();
        }
        note_blocker(Blocker { table, block: 0, keys: 0, holder, kind });
        conflict()
    }

    /// The tables whose rows it has changed.
    pub fn written(&self) -> Vec<TableId> {
        self.tables.keys().copied().collect()
    }

    /// The catalog of the transaction, to be changed. Only one transaction at a time can have one.
    pub fn change_schema(&mut self, db: &Database) -> Result<Catalog> {
        db.ensure_writable()?;
        if !self.has_schema_lock {
            if let Err(holder) = db.schema_lock.compare_exchange(0, self.id(), Ordering::SeqCst, Ordering::SeqCst) {
                return Err(self.refused(0, LockKind::Schema, holder));
            }
            self.has_schema_lock = true;
            // Rows that others have moved to new storage are not visible here.
            if crate::ddl::is_outdated(db, &self.begun_with) {
                return Err(DovetailError::StalePlan);
            }
        }
        self.start_writing(db)?;
        Ok(match &self.catalog {
            Some(own) => (**own).clone(),
            None => (*db.catalog()).clone(),
        })
    }

    /// Waits until no other transaction has changed rows of a table, and keeps new ones out.
    pub fn lock_table(&mut self, db: &Database, entry: &TableEntry) -> Result<()> {
        let state = &entry.state;
        if state.changing.load(Ordering::SeqCst) == self.id() {
            return Ok(());
        }
        // There is only one transaction that changes the schema.
        state.changing.store(self.id(), Ordering::SeqCst);
        self.changing.push(state.clone());
        let own = self.tables.contains_key(&entry.table_id()) as usize;
        let is_free = || state.writers.load(Ordering::SeqCst) <= own;
        if is_free() {
            return Ok(());
        }
        let end = Instant::now().checked_add(self.lock_wait);
        match db.wait_for(self.id(), &Wanted::Writers(entry.table_id()), || self.written(), end, is_free)? {
            true => Ok(()),
            false => Err(lock_timeout()),
        }
    }

    /// Makes `new` the catalog of the transaction. Lists of pending changes belong to the old indexes, so
    /// [`Tx::flush_deltas`] must come before the change.
    pub fn set_catalog(&mut self, mut new: Catalog) {
        debug_assert!(self.deltas.is_empty());
        new.changed();
        let mut tables = vec![];
        for (id, written) in &mut self.tables {
            if let Some(entry) = new.by_id.get(id).filter(|e| !Arc::ptr_eq(e, &written.entry)) {
                tables.push((*id, std::mem::replace(&mut written.entry, entry.clone())));
            }
        }
        self.indexed_to = self.undo.len() + 1;
        self.undo.push(Undo::Schema { catalog: self.catalog.replace(Arc::new(new)), tables });
    }

    // -----------------------------------------------------------------------------------------
    // Rows
    // -----------------------------------------------------------------------------------------

    fn lock(&mut self, db: &Database, table: TableId, key: Key) -> Result<()> {
        if let Some(shard) = db.lock_mgr.try_lock_8(table, key, self.id())? {
            self.locks.push(table, key);
            self.lock_shards |= 1 << shard;
        }
        Ok(())
    }

    fn unlock_since(&mut self, db: &Database, mark: LockMark) {
        for held in self.locks.since(mark) {
            db.lock_mgr.unlock_block(held.table, held.block, held.keys, self.snapshot.txn_id);
        }
    }

    /// Locks a row against changes by others, for `FOR UPDATE`. Fails if it has changed.
    pub fn lock_row(&mut self, db: &Database, entry: &Arc<TableEntry>, key: Key) -> Result<()> {
        self.write_to(db, entry)?;
        self.lock(db, entry.table_id(), key)?;
        let vis = db.txn_mgr.visibility_guard();
        let changed = entry.tree.get_with(&key, |row| {
            row_xmin_xmax(row).is_some_and(|(xmin, xmax)| {
                vis.has_write_conflict(xmin, &self.snapshot)
                    || (xmax != 0 && vis.has_write_conflict(xmax, &self.snapshot))
            })
        })?;
        if changed == Some(false) { Ok(()) } else { Err(conflict()) }
    }

    /// Takes over the locks of a query.
    pub fn adopt(&mut self, held: Held) {
        held.locks.into_iter().for_each(|(table, key)| self.locks.push(table, key));
        self.lock_shards |= held.shards;
        self.shares.extend(held.shares);
        self.exclusive.extend(held.exclusive);
    }

    /// Keeps others from deleting a row until the end of the transaction. The caller must then check that
    /// the row still exists.
    pub fn share_row(&mut self, db: &Database, entry: &TableEntry, key: Key) {
        let row = block_of((entry.table_id(), key));
        if db.shares.add(row, self.id()) != 0 {
            self.shares.push(row);
        }
    }

    /// Like `share_row`, but only if the row is committed or of this transaction, and nobody has deleted or
    /// changed it since. Whoever does so from now on finds the share. Returns whether that is so.
    pub fn share_live_row(&mut self, db: &Database, entry: &TableEntry, key: Key) -> Result<bool> {
        let row = block_of((entry.table_id(), key));
        let is_new = db.shares.add(row, self.id()) != 0;
        let latest = Snapshot { txn_id: self.id(), read_ts: db.txn_mgr.current_commit_ts() };
        let is_live = entry.tree.get_with(&key, row_xmin_xmax).map(|found| {
            found.flatten().is_some_and(|(xmin, xmax)| xmax == 0 && db.txn_mgr.visibility_guard().is_visible(xmin, 0, &latest))
        });
        match (&is_live, is_new) {
            (Ok(true), true) => self.shares.push(row),
            (_, true) => db.shares.remove(row, self.id()),
            _ => {}
        }
        is_live
    }

    /// [`Self::share_live_row`] for many rows, whose keys are ascending. Calls `refused` with the places of
    /// those for which it is not so.
    pub fn share_live_rows(&mut self, db: &Database, entry: &TableEntry, keys: &[Key], mut refused: impl FnMut(usize)) -> Result<()> {
        let (table, id) = (entry.table_id(), self.id());
        let is_same_block = |a: &Key, b: &Key| lock_block(*a).0 == lock_block(*b).0;
        let first = self.shares.len();
        for keys in keys.chunk_by(is_same_block) {
            let bits = keys.iter().fold(0, |bits, key| bits | lock_block(*key).1);
            let block = lock_block(keys[0]).0;
            self.shares.push((table, block, db.shares.add((table, block, bits), id)));
        }
        let latest = Snapshot { txn_id: id, read_ts: db.txn_mgr.current_commit_ts() };
        let mut at = first;
        let vis = db.txn_mgr.visibility_guard();
        // Mostly one transaction has written many rows.
        let mut last = None;
        entry.tree.get_many(keys, |i, row| {
            let is_live = row.and_then(row_xmin_xmax).is_some_and(|(xmin, xmax)| {
                xmax == 0 && (last == Some(xmin) || vis.is_visible(xmin, 0, &latest) && last.replace(xmin) != Some(xmin))
            });
            if !is_live {
                let (block, bit) = lock_block(keys[i]);
                while self.shares[at].1 != block {
                    at += 1;
                }
                let own = &mut self.shares[at];
                if own.2 & bit != 0 {
                    own.2 &= !bit;
                    db.shares.remove((table, block, bit), id);
                }
                refused(i);
            }
            true
        })
    }

    /// If another transaction relies on a row. To be called after the row was changed.
    pub fn is_shared(&self, db: &Database, entry: &TableEntry, key: Key) -> bool {
        let table = entry.table_id();
        let Some(holder) = db.shares.find(table, key, |id| id != self.id()) else { return false };
        note_blocker(Blocker { table, block: u64::from_be_bytes(key), keys: 0, holder, kind: LockKind::Share });
        true
    }

    /// Writes a row. Unless `overwrite`, there must not be one with the same key.
    pub fn put(&mut self, db: &Database, entry: &Arc<TableEntry>, key: Key, values: &[Value], overwrite: bool) -> Result<Put> {
        self.write_to(db, entry)?;
        let locks = self.locks.mark();
        let mut row = std::mem::take(&mut self.row);
        let result = encode_row(&entry.schema, self.id(), 0, values, &mut row)
            .and_then(|_| self.put_encoded(db, entry, key, &row, overwrite));
        self.row = row;
        if !matches!(result, Ok(Put::Done(_))) {
            self.unlock_since(db, locks);
        }
        result
    }

    /// If [`Self::insert_many`] knows all that must be done for a row of the table.
    pub fn can_insert_many(entry: &TableEntry) -> bool {
        !entry.indexes.iter().any(|index| index.unique || index.is_deferrable || is_list(index))
    }

    /// Inserts new rows that lie one after the other in `rows`, up to `ends`. Returns the place of the first
    /// one whose key another row has. Those before it are inserted then.
    pub fn insert_many(&mut self, db: &Database, entry: &Arc<TableEntry>, keys: &[Key], rows: &[u8], ends: &[usize]) -> Result<Option<usize>> {
        self.write_to(db, entry)?;
        let table = entry.table_id();
        let row = |i: usize| &rows[i.checked_sub(1).map_or(0, |last| ends[last])..ends[i]];
        let mut is_ascending = keys.is_sorted_by(|a, b| a < b);
        if is_ascending {
            for keys in keys.chunk_by(|a, b| lock_block(*a).0 == lock_block(*b).0) {
                let bits = keys.iter().fold(0, |bits, key| bits | lock_block(*key).1);
                let block = lock_block(keys[0]).0;
                let (new, shard) = db.lock_mgr.try_lock_block(table, block, bits, self.id())?;
                self.locks.push_block(LockedBlock { table, block, keys: new });
                self.lock_shards |= 1 << shard;
            }
        }
        // Changes of lists find their rows by the place in the undo log, so there each row needs its own.
        let has_lists = entry.indexes.iter().any(|i| is_list(i));
        let mut done = 0;
        while done < keys.len() {
            if is_ascending {
                let lsn = db.wal.current_lsn();
                let first = done;
                done += entry.tree.append_many(&keys[done..], |i| row(first + i), lsn)?;
                // Before the indexes, so that an error there undoes it.
                keys[first..done].iter().for_each(|key| self.undo_insert(table, *key, !has_lists));
                for index in &entry.indexes {
                    index.index_rows(&entry.schema, (first..done).map(|i| (&keys[i], row(i))), lsn)?;
                }
                self.add(table, (done - first) as i64);
                for i in first..done {
                    self.log(entry, keys[i], Some(row(i)))?;
                }
                // The next one needs another page, or it does not belong to the end of the table.
                is_ascending = first == 0 || done > first;
            }
            if done < keys.len() {
                if let Put::Conflict { .. } = self.put_encoded(db, entry, keys[done], row(done), false)? {
                    return Ok(Some(done));
                }
                done += 1;
            }
        }
        Ok(None)
    }

    fn put_encoded(&mut self, db: &Database, entry: &TableEntry, key: Key, row: &[u8], overwrite: bool) -> Result<Put> {
        let table = entry.table_id();
        let snapshot = self.snapshot;
        self.lock(db, table, key)?;
        let mut later = vec![];
        if entry.has_unique_index() {
            let old = entry.tree.get(&key)?;
            if !overwrite && old.as_deref().is_some_and(is_live) {
                // The key of the table comes first, as in PostgreSQL.
                let vis = db.txn_mgr.visibility_guard();
                let (xmin, xmax) = old.as_deref().and_then(row_xmin_xmax).unwrap_or_default();
                if vis.is_live_for_insert(xmin, xmax, snapshot.txn_id) {
                    return Ok(Put::Conflict { index: None, row: key });
                }
            }
            let (locks, shards) = (&mut self.locks, &mut self.lock_shards);
            let taken = db.lock_unique_keys(entry, &key, old.as_deref(), Some(row), snapshot.txn_id, Some(&mut later), |(table, key), shard| {
                locks.push(table, key);
                *shards |= 1 << shard;
            })?;
            if let Some((index, row)) = taken {
                return Ok(Put::Conflict { index: Some(index), row });
            }
        }
        let lsn = db.wal.current_lsn();
        let mut kept: Option<Arc<[u8]>> = None;
        let mut is_taken = false;
        // Deltas for lists find their rows by the place in the undo log, so there each row needs its own.
        let in_order = overwrite && self.is_in_order(table, key) && !entry.indexes.iter().any(|i| is_list(i));
        if in_order {
            db.version_store.limit_runs(snapshot.txn_id);
        }
        let mut in_run = false;
        let before = if !overwrite && entry.tree.try_append_rightmost(&key, row, lsn)? {
            None
        } else {
            let vis = db.txn_mgr.visibility_guard();
            let result = entry.tree.upsert_checked(&key, row, lsn, |old| {
                let (xmin, xmax) = row_xmin_xmax(old).unwrap_or_default();
                if !overwrite && vis.is_live_for_insert(xmin, xmax, snapshot.txn_id) {
                    is_taken = true;
                    return Err(DovetailError::DuplicateKey);
                }
                if vis.has_write_conflict(xmin, &snapshot) || (xmax != 0 && vis.has_write_conflict(xmax, &snapshot)) {
                    return Err(conflict());
                }
                // Readers must find the old version before it leaves the tree.
                if kept.is_none() && xmin != snapshot.txn_id {
                    if xmax == 0 {
                        let row: Arc<[u8]> = old.into();
                        in_run = in_order && db.version_store.push_to_run(table, key, xmin, snapshot.txn_id, old);
                        if !in_run {
                            db.version_store.push_old_version(table, &key, xmin, snapshot.txn_id, row.clone());
                        }
                        kept = Some(row);
                    } else if xmax != snapshot.txn_id && db.txn_mgr.active_txn_count() > 1 {
                        db.version_store.push_old_version(table, &key, xmin, xmax, old);
                    }
                }
                Ok(kept.clone().unwrap_or_else(|| old.into()))
            });
            match result {
                Err(_) if is_taken => return Ok(Put::Conflict { index: None, row: key }),
                result => result?,
            }
        };
        let in_version_store = kept.is_some();
        // Before the indexes, so that an error there undoes it.
        match &before {
            Some(_) if in_run => self.undo_from_run(table, 1),
            Some(old) => self.undo.push(Undo::Restore { table, key, row: old.clone(), in_version_store }),
            None => self.undo_insert(table, key, !entry.indexes.iter().any(|i| is_list(i))),
        }
        // Deleted rows are in no index.
        let old = before.as_deref().filter(|row| is_live(row));
        self.change_indexes(entry, key, old, Some(row), lsn)?;
        if old.is_none() {
            self.add(table, 1);
        }
        self.log(entry, key, Some(row))?;
        Ok(Put::Done(later))
    }

    /// Adds an inserted row to the undo log.
    fn undo_insert(&mut self, table: TableId, key: Key, may_join: bool) {
        match self.undo.last_mut() {
            Some(Undo::Delete { table: last_table, key: last, count })
                if may_join
                    && *last_table == table
                    && *count < u32::MAX
                    && decode_i64_key(last).checked_add(1) == Some(decode_i64_key(&key)) =>
            {
                *last = key;
                *count += 1;
            }
            _ => self.undo.push(Undo::Delete { table, key, count: 1 }),
        }
    }

    /// To be called for each row that is replaced: if many in a row have come in the order of their keys.
    fn is_in_order(&mut self, table: TableId, key: Key) -> bool {
        let Some(written) = self.tables.get_mut(&table) else { return false };
        written.ascending = if written.last < key { written.ascending + 1 } else { 0 };
        written.last = key;
        written.ascending >= MIN_RUN
    }

    /// Adds a row whose old version was put into a run to the undo log.
    fn undo_from_run(&mut self, table: TableId, more: u32) {
        match self.undo.last_mut() {
            Some(Undo::RestoreFromRun { table: last, count }) if *last == table && *count <= u32::MAX - more => *count += more,
            _ => self.undo.push(Undo::RestoreFromRun { table, count: more }),
        }
    }

    /// Hands the old versions of rows to the version store. Returns false if there is no room in runs for
    /// all of them.
    fn keep_old(&mut self, db: &Database, table: TableId, old: &mut Pending) -> bool {
        if old.keys.is_empty() {
            return true;
        }
        let xmax = self.snapshot.txn_id;
        let done = db.version_store.push_many_to_run(table, xmax, &OldRows { keys: &old.keys, xmins: &old.xmins, ends: &old.ends, rows: &old.rows });
        if done > 0 {
            self.undo_from_run(table, done as u32);
        }
        for i in done..old.keys.len() {
            let row: Arc<[u8]> = old.rows[i.checked_sub(1).map_or(0, |previous| old.ends[previous])..old.ends[i]].into();
            db.version_store.push_old_version(table, &old.keys[i], old.xmins[i], xmax, row.clone());
            self.undo.push(Undo::Restore { table, key: old.keys[i], row, in_version_store: true });
        }
        let is_done = done == old.keys.len();
        old.keys.clear();
        old.xmins.clear();
        old.ends.clear();
        old.rows.clear();
        is_done
    }

    fn add(&mut self, table: TableId, rows: i64) {
        if let Some(written) = self.tables.get_mut(&table) {
            written.added += rows;
        }
    }

    fn log(&mut self, entry: &TableEntry, key: Key, row: Option<&[u8]>) -> Result<()> {
        if !entry.temporary {
            let len = row.map_or(IS_DELETE, |row| row.len() as u32);
            let (change, mut head) = (Logged { table: entry.table_id(), key, len }, [0; Logged::HEAD]);
            let head_len = change.write(self.last_logged, &mut head);
            self.arena.push(&head[..head_len], row.unwrap_or_default())?;
            self.last_logged = Some((change.table, key));
            self.logged += 1;
        }
        Ok(())
    }

    /// Takes the change over into the indexes. It is the last one in the undo log.
    fn change_indexes(&mut self, entry: &TableEntry, key: Key, old: Option<&[u8]>, new: Option<&[u8]>, lsn: Lsn) -> Result<()> {
        let mut has_lists = false;
        for index in &entry.indexes {
            if is_list(index) {
                has_lists = true;
                continue;
            }
            match (old, new) {
                (_, Some(new)) => index.replace_row(&entry.schema, &key, old, new, lsn)?,
                (Some(old), None) => index.unindex_row(&entry.schema, &key, old, lsn)?,
                (None, None) => {}
            }
        }
        if has_lists {
            let (old, new) = (old.map(<[u8]>::to_vec), new.map(<[u8]>::to_vec));
            self.delta_bytes += old.iter().chain(&new).map(Vec::len).sum::<usize>();
            self.deltas.push(Delta { table: entry.table_id(), key, old, new, undo: self.undo.len() - 1 });
        }
        Ok(())
    }

    /// To be called before rows are deleted, and before any page or the states of transactions are locked.
    pub fn prepare_deletes(&mut self, db: &Database) {
        if self.seen_by_all == 0 {
            self.seen_by_all = db.txn_mgr.oldest_needed_ts();
        }
    }

    /// The creator that a deleted row must name: none if everybody sees the row as created. Then the row
    /// does not get longer when it is deleted, and stays on its page.
    fn creator_of_deleted(&self, vis: &VisibilityGuard, xmin: TxnId) -> TxnId {
        if vis.commit_ts_of(xmin).is_some_and(|ts| ts < self.seen_by_all) { 0 } else { xmin }
    }

    /// Deletes a row. Returns whether there was one that the transaction sees.
    pub fn delete(&mut self, db: &Database, entry: &Arc<TableEntry>, key: Key) -> Result<bool> {
        self.write_to(db, entry)?;
        let locks = self.locks.mark();
        let result = self.delete_locked(db, entry, key);
        if !matches!(result, Ok(true)) {
            self.unlock_since(db, locks);
        }
        result
    }

    fn delete_locked(&mut self, db: &Database, entry: &TableEntry, key: Key) -> Result<bool> {
        let table = entry.table_id();
        let snapshot = self.snapshot;
        self.prepare_deletes(db);
        self.lock(db, table, key)?;
        let Some(old) = entry.tree.get_with(&key, |row| Arc::<[u8]>::from(row))? else { return Ok(false) };
        let (xmin, xmax) = row_xmin_xmax(&old).unwrap_or_default();
        {
            let vis = db.txn_mgr.visibility_guard();
            if vis.has_write_conflict(xmin, &snapshot) || (xmax != 0 && vis.has_write_conflict(xmax, &snapshot)) {
                return Err(conflict());
            }
            if !vis.is_visible(xmin, xmax, &snapshot) {
                return Ok(false);
            }
        }
        if entry.has_unique_index() {
            let (locks, shards) = (&mut self.locks, &mut self.lock_shards);
            db.lock_unique_keys(entry, &key, Some(&old), None, snapshot.txn_id, None, |(table, key), shard| {
                locks.push(table, key);
                *shards |= 1 << shard;
            })?;
        }
        let lsn = db.wal.current_lsn();
        let in_version_store = xmin != snapshot.txn_id;
        if in_version_store {
            db.version_store.push_old_version(table, &key, xmin, snapshot.txn_id, old.clone());
        }
        // First, so that an error in the next step undoes the version.
        self.undo.push(Undo::Restore { table, key, row: old.clone(), in_version_store });
        let creator = self.creator_of_deleted(&db.txn_mgr.visibility_guard(), xmin);
        let mut deleted = vec![];
        rewrite_row_mvcc(&old, creator, snapshot.txn_id, &mut deleted);
        entry.tree.insert(&key, &deleted, lsn, true)?;
        self.change_indexes(entry, key, Some(&old), None, lsn)?;
        self.add(table, -1);
        self.log(entry, key, None)?;
        Ok(true)
    }

    /// Deletes rows of a table without indexes, or replaces them by `new`: their encoded bytes and the
    /// end of each. Returns the number of rows changed. Keys in order are fastest. After an error the
    /// caller must undo the statement.
    pub fn write_many(&mut self, db: &Database, entry: &Arc<TableEntry>, keys: &[Key], new: Option<(&[u8], &[usize])>) -> Result<u64> {
        debug_assert!(keys.is_empty() || entry.indexes.is_empty());
        self.change_many(db, entry, keys, new, &mut |_, _| Ok(()))
    }

    /// Deletes rows like [`Self::write_many`], but the table may have any indexes that [`Self::can_delete_many`]
    /// accepts. `deleted` gets every row that was there; it must not use the database.
    pub fn delete_many(&mut self, db: &Database, entry: &Arc<TableEntry>, keys: &[Key], deleted: &mut dyn FnMut(Key, &[u8]) -> Result<()>) -> Result<u64> {
        debug_assert!(Self::can_delete_many(entry));
        let mut gone: Vec<Vec<Vec<u8>>> = vec![vec![]; entry.indexes.len()];
        let count = self.change_many(db, entry, keys, None, &mut |key, row| {
            for (index, gone) in entry.indexes.iter().zip(&mut gone) {
                index.push_keys(&entry.schema, &key, row, gone)?;
            }
            deleted(key, row)
        })?;
        let lsn = db.wal.current_lsn();
        for (index, gone) in entry.indexes.iter().zip(gone) {
            index.remove_keys(gone, lsn)?;
        }
        Ok(count)
    }

    pub fn can_delete_many(entry: &TableEntry) -> bool {
        !entry.indexes.iter().any(|index| is_list(index))
    }

    fn change_many(
        &mut self,
        db: &Database,
        entry: &Arc<TableEntry>,
        keys: &[Key],
        new: Option<(&[u8], &[usize])>,
        deleted: &mut dyn FnMut(Key, &[u8]) -> Result<()>,
    ) -> Result<u64> {
        if keys.is_empty() {
            return Ok(0);
        }
        db.version_store.limit_runs(self.id());
        let has_unique_index = entry.has_unique_index();
        self.write_to(db, entry)?;
        if new.is_none() {
            self.prepare_deletes(db);
        }
        let table = entry.table_id();
        let snap = self.snapshot;
        let vis = db.txn_mgr.visibility_guard();
        let conflicts =
            |xmin, xmax| vis.has_write_conflict(xmin, &snap) || (xmax != 0 && vis.has_write_conflict(xmax, &snap));
        let in_run = keys.len() >= MIN_RUN && keys.is_sorted_by_key(|key| u64::from_be_bytes(*key));
        let mut changed = 0;
        let mut recorded = None;
        // Locks are taken for all following keys of a block. `ahead` are the new ones of keys not reached yet.
        let (mut locked_to, mut block, mut ahead) = (0, 0, 0u64);
        // The last versions without a conflict, and whether they are visible. Neighbours often have the same.
        let mut checked = None;
        // The last creator, and what it is replaced by in deleted rows.
        let mut named = None;
        // Snapshot readers must find the old version before it leaves the tree. They do not see a page until it
        // is done, so that its old versions can wait until then.
        let shared = RefCell::new((&mut *self, Pending::default(), in_run));
        let result = entry.tree.update_many_by_leaf(keys, db.wal.current_lsn(), |i, old, out| {
            let (tx, pending, in_run) = &mut *shared.borrow_mut();
            let key = keys[i];
            if i >= locked_to {
                let mut wanted = 0;
                block = lock_block(key).0;
                for &next in &keys[i..] {
                    let (next_block, bit) = lock_block(next);
                    if next_block != block {
                        break;
                    }
                    wanted |= bit;
                    locked_to += 1;
                }
                let (new, shard) = db.lock_mgr.try_lock_block(table, block, wanted, snap.txn_id)?;
                ahead = new;
                tx.lock_shards |= 1 << shard;
                tx.locks.push_block(LockedBlock { table, block, keys: new });
            }
            let versions = old.and_then(row_xmin_xmax);
            let visible = match (versions, checked) {
                (None, _) => false,
                (Some(versions), Some((last, visible))) if versions == last => visible,
                (Some((xmin, xmax)), _) => {
                    if conflicts(xmin, xmax) {
                        return Err(conflict());
                    }
                    let visible = vis.is_visible(xmin, xmax, &snap);
                    checked = Some(((xmin, xmax), visible));
                    visible
                }
            };
            match new {
                Some((bytes, ends)) => {
                    let start = i.checked_sub(1).map_or(0, |previous| ends[previous]);
                    out.extend_from_slice(&bytes[start..ends[i]]);
                }
                None => match (old, versions) {
                    (Some(old), Some((xmin, _))) if visible => {
                        let creator = match named {
                            Some((last, creator)) if last == xmin => creator,
                            _ => tx.creator_of_deleted(&vis, xmin),
                        };
                        named = Some((xmin, creator));
                        rewrite_row_mvcc(old, creator, snap.txn_id, out)
                    }
                    _ => {
                        let bit = lock_block(key).1;
                        if ahead & bit != 0 {
                            ahead &= !bit;
                            db.lock_mgr.unlock_one_8(table, key, snap.txn_id);
                            tx.locks.forget(table, key);
                        }
                        return Ok(false);
                    }
                },
            }
            if recorded == Some(i) {
                return Ok(true);
            }
            if let (Some(old), None) = (old, new) {
                if has_unique_index {
                    let (locks, shards) = (&mut tx.locks, &mut tx.lock_shards);
                    db.lock_unique_keys(entry, &key, Some(old), None, snap.txn_id, None, |(table, key), shard| {
                        locks.push(table, key);
                        *shards |= 1 << shard;
                    })?;
                }
                deleted(key, old)?;
            }
            tx.log(entry, key, new.map(|_| &out[..]))?;
            match old {
                Some(old) => {
                    let (xmin, _) = versions.unwrap_or((snap.txn_id, 0));
                    let keep = xmin != snap.txn_id;
                    if keep && *in_run {
                        pending.keys.push(key);
                        pending.xmins.push(xmin);
                        pending.rows.extend_from_slice(old);
                        pending.ends.push(pending.rows.len());
                    } else {
                        // What is undone must be in order.
                        *in_run &= tx.keep_old(db, table, pending);
                        let row: Arc<[u8]> = old.into();
                        if keep {
                            db.version_store.push_old_version(table, &key, xmin, snap.txn_id, row.clone());
                        }
                        tx.undo.push(Undo::Restore { table, key, row, in_version_store: keep });
                    }
                }
                None => {
                    *in_run &= tx.keep_old(db, table, pending);
                    tx.undo_insert(table, key, true)
                }
            }
            changed += 1;
            recorded = Some(i);
            Ok(true)
        }, || {
            let (tx, pending, in_run) = &mut *shared.borrow_mut();
            *in_run &= tx.keep_old(db, table, pending);
        });
        drop(shared);
        drop(vis);
        result?;
        if new.is_none() {
            self.add(table, -(changed as i64));
        }
        Ok(changed)
    }

    /// Changes the row with this key in a table without indexes, finding it only once. `change` decides
    /// what to do; it must not use the database and may be called twice. Returns whether the row was
    /// changed, or `None` if nothing was done because the row is not simply there: others have changed or
    /// locked it, or there is no such row anymore. After an error the caller must undo the statement.
    pub fn rewrite(
        &mut self,
        db: &Database,
        entry: &Arc<TableEntry>,
        key: Key,
        mut change: impl FnMut(&[u8], &mut Vec<u8>) -> Result<Rewrite>,
    ) -> Result<Option<bool>> {
        debug_assert!(entry.indexes.is_empty());
        self.write_to(db, entry)?;
        let table = entry.table_id();
        let snap = self.snapshot;
        let locks = self.locks.mark();
        match self.lock(db, table, key) {
            Err(e) if e.sqlstate() == "40001" => {
                let _ = take_blocker();
                return Ok(None);
            }
            result => result?,
        }
        let in_order = self.is_in_order(table, key);
        if in_order {
            db.version_store.limit_runs(snap.txn_id);
        }
        let Some(written) = self.tables.get_mut(&table) else { return Ok(None) };
        let mut hint = std::mem::take(&mut written.hint);
        let mut done = None;
        let mut is_recorded = false;
        let tx = &mut *self;
        let mut settled = tx.settled.filter(|s| s.times >= Settled::MIN_TIMES && s.read_ts <= snap.read_ts);
        // The states of transactions must not be locked while the page is.
        let mut vis = settled.is_none().then(|| db.txn_mgr.visibility_guard());
        let mut change_row = |settled: Option<Settled>, vis: Option<&VisibilityGuard>, is_other: &mut bool, old: Option<&[u8]>, out: &mut Vec<u8>| {
            let Some(old) = old else { return Ok(false) };
            let Some((xmin, xmax)) = row_xmin_xmax(old) else { return Ok(false) };
            if xmax != 0 {
                return Ok(false);
            }
            let commit_ts = match (settled, vis) {
                (Some(settled), _) if settled.xmin == xmin => settled.commit_ts,
                (_, None) => {
                    *is_other = true;
                    return Ok(false);
                }
                (_, Some(vis)) => {
                    if vis.has_write_conflict(xmin, &snap) || !vis.is_visible(xmin, xmax, &snap) {
                        return Ok(false);
                    }
                    // None for rows of the transaction itself.
                    let commit_ts = vis.commit_ts_of(xmin);
                    if let (Some(commit_ts), false) = (commit_ts, is_recorded) {
                        let times = tx.settled.filter(|s| s.xmin == xmin).map_or(0, |s| s.times);
                        tx.settled = Some(Settled { xmin, commit_ts, read_ts: snap.read_ts, times: times.saturating_add(1) });
                    }
                    commit_ts.unwrap_or(Timestamp::MAX)
                }
            };
            let is_delete = match change(old, out)? {
                Rewrite::Nothing => {
                    done = Some(false);
                    return Ok(false);
                }
                Rewrite::Delete => {
                    let creator = if commit_ts < tx.seen_by_all { 0 } else { xmin };
                    rewrite_row_mvcc(old, creator, snap.txn_id, out);
                    true
                }
                Rewrite::Update => false,
            };
            done = Some(true);
            if std::mem::replace(&mut is_recorded, true) {
                return Ok(true);
            }
            tx.log(entry, key, (!is_delete).then_some(&out[..]))?;
            // Snapshot readers must find the old version before it leaves the tree.
            let keep = xmin != snap.txn_id;
            if keep && in_order && db.version_store.push_to_run(table, key, xmin, snap.txn_id, old) {
                tx.undo_from_run(table, 1);
            } else {
                let row: Arc<[u8]> = old.into();
                if keep {
                    db.version_store.push_old_version(table, &key, xmin, snap.txn_id, row.clone());
                }
                tx.undo.push(Undo::Restore { table, key, row, in_version_store: keep });
            }
            if is_delete {
                tx.add(table, -1);
            }
            Ok(true)
        };
        let result = loop {
            let mut is_other = false;
            let result = entry.tree.update_near(&mut hint, &[key], db.wal.current_lsn(), |_, old, out| {
                change_row(settled, vis.as_ref(), &mut is_other, old, out)
            });
            if !is_other {
                break result;
            }
            settled = None;
            vis = Some(db.txn_mgr.visibility_guard());
        };
        drop(vis);
        if let Some(written) = self.tables.get_mut(&table) {
            written.hint = hint;
        }
        result?;
        if done != Some(true) {
            self.unlock_since(db, locks);
        }
        Ok(done)
    }

    /// Adds rows with new keys to a table without indexes.
    pub fn add_many(&mut self, db: &Database, entry: &Arc<TableEntry>, keys: &[Key], rows: &[u8], ends: &[usize]) -> Result<()> {
        let added = self.write_many(db, entry, keys, Some((rows, ends)))?;
        self.add(entry.table_id(), added as i64);
        Ok(())
    }

    pub fn has_any_deltas(&self) -> bool {
        !self.deltas.is_empty()
    }

    /// If words of rows in this table wait for [`Tx::flush_deltas`].
    pub fn has_deltas(&self, table: TableId) -> bool {
        self.deltas.iter().any(|d| d.table == table)
    }

    /// Before a statement that uses none of the lists. Many changes at once are written much faster, but
    /// they must not take too much memory.
    pub fn flush_many_deltas(&mut self, db: &Database) -> Result<()> {
        if self.deltas.len() < 4096 && self.delta_bytes < 4 << 20 { Ok(()) } else { self.flush_deltas(db) }
    }

    /// Brings GIN and full-text indexes up to date. Must come before the transaction reads them.
    pub fn flush_deltas(&mut self, db: &Database) -> Result<()> {
        self.delta_bytes = 0;
        if self.deltas.is_empty() {
            return Ok(());
        }
        // First, so that a rollback also takes out what an error leaves half done.
        self.indexed_to = self.undo.len();
        let mut changes: HashMap<TableId, FxHashMap<Key, (Option<Vec<u8>>, Option<Vec<u8>>)>> = HashMap::new();
        for delta in std::mem::take(&mut self.deltas) {
            match changes.entry(delta.table).or_default().entry(delta.key) {
                Entry::Vacant(e) => {
                    e.insert((delta.old, delta.new));
                }
                Entry::Occupied(mut e) => e.get_mut().1 = delta.new,
            }
        }
        let lsn = db.wal.current_lsn();
        for (table, rows) in changes {
            let entry = &self.tables[&table].entry;
            let rows: Vec<_> = rows.into_iter().filter(|(_, (old, new))| old != new).map(|(k, (old, new))| (k, old, new)).collect();
            for index in entry.indexes.iter().filter(|i| is_list(i)) {
                index.apply_gin_fts_deltas(&entry.schema, &rows, lsn)?;
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Going back
    // -----------------------------------------------------------------------------------------

    pub fn mark(&self) -> Mark {
        let rows_in_last = match self.undo.last() {
            Some(Undo::Delete { count, .. } | Undo::RestoreFromRun { count, .. }) => *count,
            _ => 0,
        };
        let (undo, logged) = (self.undo.len(), self.logged);
        Mark { undo, rows_in_last, logged, arena: self.arena.len(), locks: self.locks.mark(), deferred: self.deferred.mark() }
    }

    pub fn savepoint(&mut self, name: &str) {
        self.savepoints.push((name.to_owned(), self.mark()));
    }

    fn find_savepoint(&self, name: &str) -> Result<usize> {
        let found = self.savepoints.iter().rposition(|(n, _)| n == name);
        found.ok_or_else(|| DovetailError::sql("3B001", format!("savepoint \"{name}\" does not exist")))
    }

    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        let at = self.find_savepoint(name)?;
        self.savepoints.truncate(at);
        Ok(())
    }

    pub fn rollback_to_savepoint(&mut self, db: &Database, name: &str) -> Result<()> {
        let at = self.find_savepoint(name)?;
        self.undo_to(db, self.savepoints[at].1);
        self.savepoints.truncate(at + 1);
        Ok(())
    }

    pub fn undo_to(&mut self, db: &Database, mark: Mark) {
        self.deferred.undo_to(mark.deferred);
        self.deltas.retain(|d| d.undo < mark.undo);
        self.undo_rows(db, mark.undo, mark.rows_in_last);
        self.indexed_to = self.indexed_to.min(mark.undo);
        self.logged = mark.logged;
        self.last_logged = None;
        self.arena.truncate(mark.arena);
        // Only now, when the rows are as they were.
        self.unlock_since(db, mark.locks);
    }

    /// Undoes everything after `target` in the undo log, and in the entry before it all rows but the first
    /// `rows_before`. Errors cannot be reported to anybody who could
    /// do something about them.
    fn undo_rows(&mut self, db: &Database, target: usize, rows_before: u32) {
        let id = self.id();
        let lsn = db.wal.current_lsn();
        // Rows to delete from a table without indexes, at most so many at once.
        const MAX_KEYS: usize = 65536;
        let mut inserted: Vec<Key> = vec![];
        loop {
            // The entry before the target may have got more rows.
            let is_done = self.undo.len() <= target;
            let keep = if is_done { rows_before } else { 0 };
            let at = self.undo.len().wrapping_sub(1);
            let undo = match self.undo.last_mut() {
                // The last one of several rows.
                Some(Undo::Delete { table, key, count }) if *count > keep.max(1) => {
                    let last = *key;
                    *key = encode_i64_key(decode_i64_key(key) - 1);
                    *count -= 1;
                    Undo::Delete { table: *table, key: last, count: 1 }
                }
                Some(Undo::RestoreFromRun { table, count }) if *count > keep.max(1) => {
                    *count -= 1;
                    Undo::RestoreFromRun { table: *table, count: 1 }
                }
                _ if is_done => break,
                _ => match self.undo.pop() {
                    Some(undo) => undo,
                    None => break,
                },
            };
            let (table, key, row, in_store, in_run) = match undo {
                Undo::Schema { catalog, tables } => {
                    for (id, entry) in tables {
                        if let Some(written) = self.tables.get_mut(&id) {
                            written.entry = entry;
                        }
                    }
                    if let Some(undone) = std::mem::replace(&mut self.catalog, catalog) {
                        let before = self.catalog.clone().unwrap_or_else(|| db.catalog());
                        db.drop_trees([&*undone], &before);
                    }
                    continue;
                }
                Undo::Delete { table, key, .. } => (table, key, None, false, false),
                Undo::Restore { table, key, row, in_version_store } => (table, key, Some(row), in_version_store, false),
                Undo::RestoreFromRun { table, .. } => {
                    let last = db.version_store.last_in_run(table, id);
                    debug_assert!(matches!(last, Ok(Some(_))), "the version of an open transaction is missing");
                    let Ok(Some((key, row))) = last else { continue };
                    (table, key, Some(row.into()), true, true)
                }
            };
            let Some(written) = self.tables.get_mut(&table) else { continue };
            let entry = written.entry.clone();
            if row.is_none() && entry.indexes.is_empty() {
                written.added -= 1;
                inserted.push(key);
                let has_more = match self.undo.last() {
                    Some(Undo::Delete { table: next, count, .. }) if *next == table => self.undo.len() > target || *count > rows_before,
                    _ => false,
                };
                if !has_more || inserted.len() >= MAX_KEYS {
                    let _ = entry.tree.delete_batch(&inserted, lsn);
                    inserted.clear();
                }
                continue;
            }
            let current = entry.tree.get(&key).ok().flatten().filter(|row| is_live(row));
            let previous = row.as_deref().filter(|row| is_live(row));
            written.added += previous.is_some() as i64 - current.is_some() as i64;
            // The old version goes back into the tree before it leaves the version store, so that readers
            // always find it.
            let _ = match &row {
                Some(row) => entry.tree.insert(&key, row, lsn, true),
                None => entry.tree.delete(&key, lsn).map(|_| ()),
            };
            for index in &entry.indexes {
                if is_list(index) && at >= self.indexed_to {
                    continue;
                }
                let _ = match (&current, previous) {
                    (current, Some(previous)) => index.replace_row(&entry.schema, &key, current.as_deref(), previous, lsn),
                    (Some(current), None) => index.unindex_row(&entry.schema, &key, current, lsn),
                    (None, None) => Ok(()),
                };
            }
            if in_run {
                db.version_store.remove_last_from_run(table, id);
            } else if in_store {
                db.version_store.pop_version_by_xmax(table, &key, id);
            }
        }
    }

    pub fn rollback(mut self, db: &Database) {
        self.roll_back(db);
    }

    fn roll_back(&mut self, db: &Database) {
        let has_changes = !self.undo.is_empty();
        self.deltas.clear();
        self.undo_rows(db, 0, 0);
        if has_changes {
            db.txn_mgr.abort(self.id());
        } else {
            db.txn_mgr.end_read_only(self.id());
        }
        self.release(db);
    }

    /// Gives back all locks.
    fn release(&mut self, db: &Database) {
        for written in self.tables.values() {
            written.entry.state.writers.fetch_sub(1, Ordering::SeqCst);
        }
        self.tables.clear();
        self.shares.drain(..).for_each(|row| db.shares.remove(row, self.snapshot.txn_id));
        self.exclusive.drain(..).for_each(|row| db.exclusive.remove(row, self.snapshot.txn_id));
        for state in self.changing.drain(..) {
            state.changing.store(0, Ordering::SeqCst);
        }
        if std::mem::take(&mut self.has_schema_lock) {
            db.schema_lock.store(0, Ordering::SeqCst);
        }
        db.lock_mgr.release_blocks(self.id(), &self.locks.blocks, self.lock_shards);
        self.locks.blocks.clear();
        if std::mem::take(&mut self.has_written) {
            db.pool.end_write_txn();
        }
    }

    // -----------------------------------------------------------------------------------------
    // Commit
    // -----------------------------------------------------------------------------------------

    pub fn commit(mut self, db: &Database) -> Result<()> {
        match self.commit_changes(db) {
            Ok(()) => {
                self.release(db);
                if !self.undo.is_empty() {
                    db.collect_old_versions();
                }
                // Outside of the transaction, which would make the checkpoint wait.
                db.maybe_auto_checkpoint();
                Ok(())
            }
            Err(e) => {
                self.roll_back(db);
                Err(e)
            }
        }
    }

    fn commit_changes(&mut self, db: &Database) -> Result<()> {
        if !self.has_written {
            db.txn_mgr.end_read_only(self.id());
            return Ok(());
        }
        self.flush_deltas(db)?;
        if self.logged > 0 || self.catalog.is_some() {
            db.log_json_keys()?;
        }
        let serializable = self.is_serializable.then(|| db.serializable.lock().unwrap());
        if serializable.is_some() && self.reads.values().any(|t| t.last_commit.load(Ordering::Relaxed) > self.snapshot.read_ts) {
            let message = "could not serialize access due to read/write dependencies among transactions";
            return Err(DovetailError::sql("40001", message));
        }
        // A checkpoint must find the rows and the catalog either both committed or not at all.
        let _gate = db.checkpoint_gate.read().unwrap();
        let changes = match &self.catalog {
            Some(own) => catalog::difference(&db.catalog(), own),
            None => vec![],
        };
        if self.logged > 0 || !changes.is_empty() {
            self.write_log(db, &changes)?;
        }
        let id = self.id();
        if let Some(own) = self.catalog.take() {
            let earlier = self.undo.iter().filter_map(|u| match u {
                Undo::Schema { catalog, .. } => catalog.as_deref(),
                _ => None,
            });
            db.set_catalog(id, own, earlier);
        } else {
            db.txn_mgr.commit(id);
        }
        for written in self.tables.values() {
            written.entry.state.rows.fetch_add(written.added, Ordering::Relaxed);
            if serializable.is_some() {
                written.entry.state.last_commit.store(db.txn_mgr.current_commit_ts(), Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Writes `changes` of the catalog to the log and then the rows, which may be in new tables.
    fn write_log(&mut self, db: &Database, changes: &[Vec<u8>]) -> Result<()> {
        let id = self.snapshot.txn_id;
        let count = changes.len() + self.logged;
        if let Some(file) = self.arena.spilled()? {
            let mut file = BufReader::with_capacity(64 * 1024, file);
            let (mut r, mut row) = (Logged { table: 0, key: [0; 8], len: 0 }, Vec::with_capacity(2048));
            db.wal.commit_chunked_batch(id, count.div_ceil(FILE_CHUNK), |chunk, lsn, previous, out| {
                let mut result = Ok(());
                WalRecord::encode_batch_ops_into(lsn, id, previous, out, |w| {
                    let first = chunk * FILE_CHUNK;
                    for i in first..(first + FILE_CHUNK).min(count) {
                        if let Some(change) = changes.get(i) {
                            w.put_row(CATALOG_TABLE, &[0; 8], change);
                            continue;
                        }
                        result = r.read_next(&mut file);
                        if result.is_ok() {
                            row.resize(r.size(), 0);
                            result = file.read_exact(&mut row);
                        }
                        match (&result, r.len) {
                            (Err(_), _) => return,
                            (Ok(()), IS_DELETE) => w.delete_row(r.table, &r.key),
                            (Ok(()), _) => w.put_row(r.table, &r.key, &row),
                        }
                    }
                });
                Ok(result?)
            })?;
            return Ok(());
        }
        let arena = &self.arena.ram;
        let records = count.div_ceil(LOG_CHUNK);
        db.wal.commit_streaming_batch(id, records, |first, out| {
            let (mut rest, mut r) = (&arena[..], Logged { table: 0, key: [0; 8], len: 0 });
            if count == 1 && !rest.is_empty() {
                r.read_next(&mut rest)?;
                if r.len == IS_DELETE {
                    WalRecord::encode_delete_row_into(first, id, 0, r.table, &r.key, out);
                } else {
                    WalRecord::encode_put_row_into(first, id, 0, r.table, &r.key, rest, out);
                }
                return Ok(());
            }
            out.reserve(arena.len() + records * 64 + 64);
            for record in 0..records {
                let lsn = first + record as u64;
                let previous = if record == 0 { 0 } else { lsn - 1 };
                let mut result = Ok(());
                WalRecord::encode_batch_ops_into(lsn, id, previous, out, |w| {
                    let from = record * LOG_CHUNK;
                    for i in from..(from + LOG_CHUNK).min(count) {
                        if let Some(change) = changes.get(i) {
                            w.put_row(CATALOG_TABLE, &[0; 8], change);
                            continue;
                        }
                        result = r.read_next(&mut rest);
                        if result.is_err() {
                            return;
                        }
                        let (row, after) = rest.split_at(r.size());
                        rest = after;
                        if r.len == IS_DELETE {
                            w.delete_row(r.table, &r.key);
                        } else {
                            w.put_row(r.table, &r.key, row);
                        }
                    }
                });
                result?;
            }
            Ok(())
        })?;
        Ok(())
    }
}

/// How the database lets transactions change tables and the schema.
impl Database {
    /// If this is the catalog that is committed now.
    pub(crate) fn is_catalog(&self, catalog: &Arc<Catalog>) -> bool {
        Arc::ptr_eq(&self.catalog.read().unwrap(), catalog)
    }

    pub(crate) fn catalog(&self) -> Arc<Catalog> {
        self.catalog.read().unwrap().clone()
    }

    /// Counts a transaction, or 0 for a write outside of one, among the writers of a table. Does nothing and
    /// returns the other one if somebody changes the definition of the table.
    pub(crate) fn enter_table(&self, entry: &TableEntry, id: TxnId) -> Result<Option<TxnId>> {
        let state = &entry.state;
        // `SeqCst` here and in `Tx::lock_table`: one of the two sees the other.
        state.writers.fetch_add(1, Ordering::SeqCst);
        let changing = state.changing.load(Ordering::SeqCst);
        if changing == id && id != 0 {
            return Ok(None);
        }
        if changing == 0 && state.current.load(Ordering::SeqCst) == entry.definition {
            return Ok(None);
        }
        state.writers.fetch_sub(1, Ordering::SeqCst);
        if changing == 0 { Err(DovetailError::StalePlan) } else { Ok(Some(changing)) }
    }

    /// The committed catalog and a new transaction that sees exactly what belongs to it.
    pub(crate) fn begin_view(&self) -> (Arc<Catalog>, Snapshot) {
        let catalog = self.catalog.read().unwrap();
        let snapshot = self.txn_mgr.begin();
        (catalog.clone(), snapshot)
    }

    /// The same for a transaction that goes on.
    fn renewed_view(&self, id: TxnId) -> (Arc<Catalog>, Snapshot) {
        let catalog = self.catalog.read().unwrap();
        let snapshot = self.txn_mgr.renew(id);
        (catalog.clone(), snapshot)
    }

    /// Commits a transaction with its catalog. `earlier` are those that it had before.
    fn set_catalog<'a>(&self, id: TxnId, new: Arc<Catalog>, earlier: impl Iterator<Item = &'a Catalog>) {
        let old = {
            // Nobody may see one without the other.
            let mut catalog = self.catalog.write().unwrap();
            self.txn_mgr.commit(id);
            std::mem::replace(&mut *catalog, new.clone())
        };
        for (id, entry) in &old.by_id {
            match new.by_id.get(id) {
                Some(after) if Arc::ptr_eq(&after.state, &entry.state) => {}
                _ => entry.state.current.store(GONE, Ordering::SeqCst),
            }
        }
        for entry in new.by_id.values() {
            entry.state.current.store(entry.definition, Ordering::SeqCst);
        }
        self.drop_trees(earlier, &new);
        self.drop_trees([&*old], &new);
    }

    /// The next checkpoint gives back the pages of trees that are in none of the `kept` tables, once
    /// nobody reads them anymore.
    fn drop_trees<'a>(&self, old: impl IntoIterator<Item = &'a Catalog>, kept: &Catalog) {
        let kept: std::collections::HashSet<*const BTree> = kept.trees().map(Arc::as_ptr).collect();
        let mut dropped = self.dropped.lock().unwrap();
        for tree in old.into_iter().flat_map(Catalog::trees) {
            if !kept.contains(&Arc::as_ptr(tree)) && !dropped.iter().any(|t| Arc::ptr_eq(t, tree)) {
                dropped.push(tree.clone());
            }
        }
    }
}
