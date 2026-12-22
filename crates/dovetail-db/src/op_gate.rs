//! Statement-level barrier: every statement enters shared; operations that replace or rewrite whole
//! tables outside the WAL (`VACUUM`, `ALTER TABLE`, `TRUNCATE`) and
//! `CREATE INDEX`, which must not miss a concurrent write, run exclusively.
//!
//! Lock order: `OpGate` -> `Database::checkpoint_lock` -> `Database::checkpoint_gate`.

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use dovetail_common::{DovetailError, Result};

thread_local! {
    /// Gates this thread has entered. Its address also identifies the thread.
    static ENTERED: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

fn thread_token() -> usize {
    ENTERED.with(|e| e as *const _ as usize)
}

#[derive(Default)]
pub(crate) struct OpGate {
    lock: RwLock<()>,
    /// `thread_token()` of the exclusive holder, or 0.
    owner: AtomicUsize,
}

impl OpGate {
    fn id(&self) -> usize {
        self as *const _ as usize
    }

    fn entered_by_this_thread(&self) -> bool {
        ENTERED.with(|e| e.borrow().contains(&self.id()))
    }

    /// Enters a statement. Nested statements on the same thread are free and cannot deadlock.
    #[inline]
    pub(crate) fn enter(&self) -> OpGuard<'_> {
        if self.entered_by_this_thread() || self.is_exclusive_here() {
            return OpGuard { entered: None };
        }
        let guard = self.lock.read().unwrap();
        ENTERED.with(|e| e.borrow_mut().push(self.id()));
        OpGuard { entered: Some((self.id(), guard)) }
    }

    /// Waits for running statements to finish and keeps new ones out until the guard is dropped.
    pub(crate) fn exclusive(&self) -> Result<ExclusiveGuard<'_>> {
        if self.entered_by_this_thread() || self.is_exclusive_here() {
            return Err(DovetailError::InvalidArgument(
                "VACUUM, ALTER TABLE and TRUNCATE cannot run inside another statement".into(),
            ));
        }
        let guard = self.lock.write().unwrap();
        self.owner.store(thread_token(), Ordering::Relaxed);
        Ok(ExclusiveGuard { gate: self, _guard: guard })
    }

    /// Like `exclusive`, but does nothing inside a statement of this thread, such as the `CREATE TABLE`
    /// or `ALTER TABLE` that an index is created for.
    pub(crate) fn exclusive_unless_nested(&self) -> Option<ExclusiveGuard<'_>> {
        self.exclusive().ok()
    }

    /// True if the calling thread holds this gate exclusively.
    pub(crate) fn is_exclusive_here(&self) -> bool {
        self.owner.load(Ordering::Relaxed) == thread_token()
    }
}

pub(crate) struct OpGuard<'a> {
    entered: Option<(usize, RwLockReadGuard<'a, ()>)>,
}

impl Drop for OpGuard<'_> {
    fn drop(&mut self) {
        if let Some((id, _)) = self.entered {
            ENTERED.with(|e| {
                let mut entered = e.borrow_mut();
                if let Some(pos) = entered.iter().rposition(|&g| g == id) {
                    entered.swap_remove(pos);
                }
            });
        }
    }
}

pub(crate) struct ExclusiveGuard<'a> {
    gate: &'a OpGate,
    _guard: RwLockWriteGuard<'a, ()>,
}

impl Drop for ExclusiveGuard<'_> {
    fn drop(&mut self) {
        self.gate.owner.store(0, Ordering::Relaxed);
    }
}
