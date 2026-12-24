//! Statement-level barrier: every statement enters shared; operations that replace or rewrite whole
//! tables outside the WAL (`VACUUM`, `ALTER TABLE`, `TRUNCATE`) and
//! `CREATE INDEX`, which must not miss a concurrent write, run exclusively.
//!
//! Lock order: `OpGate` -> `Database::checkpoint_turn` -> `Database::checkpoint_gate`.

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::marker::PhantomData;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use dovetail_common::{DovetailError, Result};

thread_local! {
    /// Gates this thread has entered. Its address also identifies the thread.
    static ENTERED: RefCell<Vec<(usize, RwLockReadGuard<'static, ()>)>> = const { RefCell::new(Vec::new()) };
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
        ENTERED.with(|e| e.borrow().iter().any(|(id, _)| *id == self.id()))
    }

    /// Enters a statement. Nested statements on the same thread are free and cannot deadlock.
    #[inline]
    pub(crate) fn enter(&self) -> OpGuard<'_> {
        if self.entered_by_this_thread() || self.is_exclusive_here() {
            return OpGuard { gate: None, thread: PhantomData };
        }
        self.lock();
        OpGuard { gate: Some(self), thread: PhantomData }
    }

    fn lock(&self) {
        let guard = self.lock.read().unwrap();
        // SAFETY: Only an `OpGuard`, which borrows the gate, or `pause`, which such a guard surrounds,
        // leaves the lock here, and its drop takes it out.
        let guard = unsafe { std::mem::transmute::<RwLockReadGuard<'_, ()>, RwLockReadGuard<'static, ()>>(guard) };
        ENTERED.with(|e| e.borrow_mut().push((self.id(), guard)));
    }

    /// Returns whether this thread had entered.
    fn unlock(&self) -> bool {
        let guard = ENTERED.with(|e| {
            let mut entered = e.borrow_mut();
            let at = entered.iter().rposition(|(id, _)| *id == self.id());
            at.map(|at| entered.swap_remove(at))
        });
        guard.is_some()
    }

    /// Calls `f`, which waits for something outside, without keeping others from running exclusively.
    /// The statement must be registered as a transaction and must not be in the middle of a change.
    pub(crate) fn pause<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Resume<'a>(&'a OpGate);
        impl Drop for Resume<'_> {
            fn drop(&mut self) {
                self.0.lock();
            }
        }
        let _resume = self.unlock().then(|| Resume(self));
        f()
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
    /// `None` inside another statement.
    gate: Option<&'a OpGate>,
    /// It belongs to its thread.
    thread: PhantomData<*const ()>,
}

impl Drop for OpGuard<'_> {
    fn drop(&mut self) {
        self.gate.map(OpGate::unlock);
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
