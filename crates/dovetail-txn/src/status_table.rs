//! Status of recent transactions. Readers take no lock per lookup and never block a commit: a table
//! scan keeps one `StatusView` for its whole run.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use dovetail_common::TxnId;

use crate::snapshot::{Timestamp, TxnStatus};

const PAGE_LEN: u64 = 4096;

/// Slot values: 0 = not known, 1 = active, 2 = aborted, otherwise `commit_ts << 2 | 3`.
const ACTIVE: u64 = 1;
const ABORTED: u64 = 2;

fn encode(status: TxnStatus) -> u64 {
    match status {
        TxnStatus::Active => ACTIVE,
        TxnStatus::Aborted => ABORTED,
        TxnStatus::Committed(ts) => ts << 2 | 3,
    }
}

fn decode(slot: u64) -> Option<TxnStatus> {
    match slot {
        0 => None,
        ACTIVE => Some(TxnStatus::Active),
        ABORTED => Some(TxnStatus::Aborted),
        _ => Some(TxnStatus::Committed(slot >> 2)),
    }
}

#[derive(Clone)]
enum Page {
    /// One slot per transaction.
    Slots(Arc<[AtomicU64]>),
    /// The aborted transactions, sorted; nothing is known about the others.
    Aborted(Arc<[TxnId]>),
}

impl Page {
    fn get(&self, txn_id: TxnId) -> Option<TxnStatus> {
        match self {
            Page::Slots(slots) => decode(slots[(txn_id % PAGE_LEN) as usize].load(Ordering::Acquire)),
            Page::Aborted(ids) => ids.binary_search(&txn_id).ok().map(|_| TxnStatus::Aborted),
        }
    }
}

/// Pages by number (`txn_id / PAGE_LEN`), sorted. Never changed, only replaced.
#[derive(Default)]
struct Directory(Vec<(u64, Page)>);

impl Directory {
    fn position(&self, number: u64) -> Result<usize, usize> {
        // Usually no page is missing in between.
        if let Some(&(first, _)) = self.0.first() {
            let guess = number.wrapping_sub(first) as usize;
            if self.0.get(guess).is_some_and(|(n, _)| *n == number) {
                return Ok(guess);
            }
        }
        self.0.binary_search_by_key(&number, |(n, _)| *n)
    }

    #[inline]
    fn get(&self, txn_id: TxnId) -> Option<TxnStatus> {
        let position = self.position(txn_id / PAGE_LEN).ok()?;
        self.0[position].1.get(txn_id)
    }
}

#[derive(Default)]
pub(crate) struct StatusTable {
    directory: RwLock<Arc<Directory>>,
    /// Incremented after each replacement of `directory`.
    version: AtomicU64,
}

impl StatusTable {
    pub(crate) fn get(&self, txn_id: TxnId) -> Option<TxnStatus> {
        self.directory.read().unwrap().get(txn_id)
    }

    pub(crate) fn view(&self) -> StatusView<'_> {
        StatusView { table: self, seen: RefCell::new(self.load()) }
    }

    fn load(&self) -> (u64, Arc<Directory>) {
        // In this order an old directory never gets a new version.
        let version = self.version.load(Ordering::Acquire);
        (version, self.directory.read().unwrap().clone())
    }

    fn replace(&self, pages: Vec<(u64, Page)>) {
        *self.directory.write().unwrap() = Arc::new(Directory(pages));
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Calls of `set`, `remove` and `prune` must not overlap.
    pub(crate) fn set(&self, txn_id: TxnId, status: TxnStatus) {
        self.store(txn_id, encode(status));
    }

    pub(crate) fn remove(&self, txn_id: TxnId) {
        self.store(txn_id, 0);
    }

    fn store(&self, txn_id: TxnId, value: u64) {
        let number = txn_id / PAGE_LEN;
        let slot = (txn_id % PAGE_LEN) as usize;
        let mut pages = {
            let directory = self.directory.read().unwrap();
            if let Ok(position) = directory.position(number) {
                if let Page::Slots(slots) = &directory.0[position].1 {
                    slots[slot].store(value, Ordering::Release);
                    return;
                }
            }
            directory.0.clone()
        };
        let slots: Arc<[AtomicU64]> = (0..PAGE_LEN).map(|_| AtomicU64::new(0)).collect();
        let position = pages.binary_search_by_key(&number, |(n, _)| *n);
        if let Ok(position) = position {
            if let Page::Aborted(ids) = &pages[position].1 {
                for id in ids.iter() {
                    slots[(id % PAGE_LEN) as usize].store(ABORTED, Ordering::Relaxed);
                }
            }
        }
        slots[slot].store(value, Ordering::Relaxed);
        match position {
            Ok(position) => pages[position].1 = Page::Slots(slots),
            Err(position) => pages.insert(position, (number, Page::Slots(slots))),
        }
        self.replace(pages);
    }

    /// Number of transactions whose status is known.
    pub(crate) fn len(&self) -> usize {
        let directory = self.directory.read().unwrap();
        let known = |page: &Page| match page {
            Page::Slots(slots) => slots.iter().filter(|s| s.load(Ordering::Relaxed) != 0).count(),
            Page::Aborted(ids) => ids.len(),
        };
        directory.0.iter().map(|(_, page)| known(page)).sum()
    }

    /// Forgets transactions committed at or before `safe_ts`. Returns their number.
    pub(crate) fn prune(&self, safe_ts: Timestamp) -> usize {
        let directory = self.directory.read().unwrap().clone();
        let newest = directory.0.last().map(|(number, _)| *number);
        let mut pruned = 0;
        let mut pages = Vec::with_capacity(directory.0.len());
        let mut changed = false;
        for (number, page) in &directory.0 {
            let Page::Slots(slots) = page else {
                pages.push((*number, page.clone()));
                continue;
            };
            let mut aborted = Vec::new();
            let mut in_use = Some(*number) == newest;
            for (id, slot) in (number * PAGE_LEN..).zip(slots.iter()) {
                match decode(slot.load(Ordering::Relaxed)) {
                    None => {}
                    Some(TxnStatus::Aborted) => aborted.push(id),
                    Some(TxnStatus::Committed(ts)) if ts <= safe_ts => {
                        slot.store(0, Ordering::Release);
                        pruned += 1;
                    }
                    Some(_) => in_use = true,
                }
            }
            if in_use {
                pages.push((*number, page.clone()));
                continue;
            }
            changed = true;
            if !aborted.is_empty() {
                pages.push((*number, Page::Aborted(aborted.into())));
            }
        }
        if changed {
            self.replace(pages);
        }
        pruned
    }
}

/// Looks up statuses without a lock, except after the set of pages has changed.
pub(crate) struct StatusView<'a> {
    table: &'a StatusTable,
    seen: RefCell<(u64, Arc<Directory>)>,
}

impl StatusView<'_> {
    #[inline]
    pub(crate) fn get(&self, txn_id: TxnId) -> Option<TxnStatus> {
        let version = {
            let seen = self.seen.borrow();
            if let Some(status) = seen.1.get(txn_id) {
                return Some(status);
            }
            seen.0
        };
        // The page may be newer than this view, or may have been replaced since.
        if self.table.version.load(Ordering::Acquire) == version {
            return None;
        }
        self.get_updated(txn_id)
    }

    #[cold]
    fn get_updated(&self, txn_id: TxnId) -> Option<TxnStatus> {
        let mut seen = self.seen.borrow_mut();
        *seen = self.table.load();
        seen.1.get(txn_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_sees_later_changes() {
        let table = StatusTable::default();
        table.set(5, TxnStatus::Aborted);
        table.set(6, TxnStatus::Committed(1));
        table.set(3 * PAGE_LEN, TxnStatus::Active);
        let view = table.view();
        // On an existing page, on a new one, and on one missing in between.
        for id in [7, 9 * PAGE_LEN, 2 * PAGE_LEN + 1] {
            assert_eq!(view.get(id), None);
            table.set(id, TxnStatus::Committed(8));
            assert_eq!(view.get(id), Some(TxnStatus::Committed(8)));
        }
        // Pages 0 and 2 are dropped or reduced; a transaction reserved long ago commits afterwards.
        assert_eq!(table.prune(8), 4);
        assert_eq!(view.get(6), None);
        assert_eq!(view.get(5), Some(TxnStatus::Aborted));
        assert_eq!(view.get(3 * PAGE_LEN), Some(TxnStatus::Active));
        for id in [8, 2 * PAGE_LEN + 2] {
            table.set(id, TxnStatus::Committed(9));
            assert_eq!(view.get(id), Some(TxnStatus::Committed(9)));
            assert_eq!(table.get(id), Some(TxnStatus::Committed(9)));
        }
        assert_eq!(view.get(5), Some(TxnStatus::Aborted));
        assert_eq!(table.len(), 4);
        table.remove(3 * PAGE_LEN);
        assert_eq!(table.len(), 3);
    }
}
