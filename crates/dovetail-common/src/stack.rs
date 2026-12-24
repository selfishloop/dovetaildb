//! Room on the stack for functions that call themselves.
//!
//! Expressions and queries can be nested deeply, and a stack that runs out ends the process. So these
//! functions ask [`is_low`] first and go on in [`grow`] if it is, on a new stack.

use std::cell::Cell;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::error::QueryCancelGuard;

/// So much must be left for everything between two questions. Without optimization it needs far more.
const RESERVE: usize = if cfg!(debug_assertions) { 640 << 10 } else { 256 << 10 };
/// Only the part that is used takes memory.
const SIZE: usize = 64 << 20;

/// The most levels of a statement: those of its nesting and the links of its chains (`1 + 1 + 1`).
///
/// Code that the compiler writes, such as that which frees an expression, does not ask [`is_low`]. All
/// levels must fit on a stack of 1 MB for it, and without optimization each takes much more.
pub const MAX_LEVELS: usize = if cfg!(debug_assertions) { 500 } else { 5000 };

thread_local! {
    /// The lowest address that the stack of this thread may reach, or 0 if nobody has asked yet.
    static END: Cell<usize> = const { Cell::new(0) };
}

/// If there is not much left of the stack.
#[inline]
pub fn is_low() -> bool {
    let here = 0u8;
    let address = std::hint::black_box(&here) as *const u8 as usize;
    let end = END.with(|end| match end.get() {
        0 => {
            end.set(find_end(address));
            end.get()
        }
        known => known,
    });
    address < end + RESERVE
}

/// Runs `f` on a new stack while this one waits.
#[cold]
#[inline(never)]
pub fn grow<R>(f: impl FnOnce() -> R) -> R {
    struct Shared<T>(T);
    // SAFETY: This thread does nothing until the other one has ended, so only one of them uses what
    // is inside at any time, and the start and end of a thread order their memory accesses.
    unsafe impl<T> Send for Shared<T> {}
    impl<T> Shared<T> {
        // A method, so that a closure takes the whole struct and not only the field.
        fn take(self) -> T {
            self.0
        }
    }

    let canceled: Option<Arc<AtomicBool>> = QueryCancelGuard::current();
    let job = Shared(f);
    let work = move || {
        let _canceled = canceled.map(QueryCancelGuard::enter);
        Shared(job.take()())
    };
    let result = std::thread::scope(|scope| {
        let thread = std::thread::Builder::new().name("dovetail-stack".into()).stack_size(SIZE);
        // Without memory for another stack there is no way to go on, as for any other allocation.
        thread.spawn_scoped(scope, work).expect("no memory for the stack of a deep statement").join()
    });
    match result {
        Ok(value) => value.take(),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[cfg(windows)]
fn find_end(_: usize) -> usize {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadStackLimits(low: *mut usize, high: *mut usize);
    }
    let (mut low, mut high) = (0, 0);
    // SAFETY: Both point to variables that live during the call.
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
    low
}

#[cfg(target_os = "linux")]
fn find_end(here: usize) -> usize {
    use std::ffi::{c_int, c_void};
    /// Larger than `pthread_attr_t` of any C library.
    #[repr(C, align(16))]
    struct Attributes([u8; 128]);
    extern "C" {
        fn pthread_self() -> usize;
        fn pthread_getattr_np(thread: usize, attributes: *mut Attributes) -> c_int;
        fn pthread_attr_getstack(attributes: *const Attributes, low: *mut *mut c_void, size: *mut usize) -> c_int;
        fn pthread_attr_destroy(attributes: *mut Attributes) -> c_int;
    }
    let mut attributes = Attributes([0; 128]);
    let (mut low, mut size) = (std::ptr::null_mut(), 0);
    // SAFETY: The attributes are filled by the first call and only used if it succeeded.
    let found = unsafe {
        pthread_getattr_np(pthread_self(), &mut attributes) == 0 && {
            let found = pthread_attr_getstack(&attributes, &mut low, &mut size) == 0;
            pthread_attr_destroy(&mut attributes);
            found
        }
    };
    // The main thread may have no limit, but its stack cannot grow into other memory.
    if found { (low as usize).max(here.saturating_sub(8 << 20)) } else { unknown_end(here) }
}

#[cfg(target_os = "macos")]
fn find_end(_: usize) -> usize {
    extern "C" {
        fn pthread_self() -> usize;
        fn pthread_get_stackaddr_np(thread: usize) -> usize;
        fn pthread_get_stacksize_np(thread: usize) -> usize;
    }
    // SAFETY: Both only read what the thread knows about itself.
    unsafe { pthread_get_stackaddr_np(pthread_self()) - pthread_get_stacksize_np(pthread_self()) }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn find_end(here: usize) -> usize {
    unknown_end(here)
}

/// A guess for systems that do not tell: threads have at least 1 MB, of which not much is used yet.
#[cfg(not(any(windows, target_os = "macos")))]
fn unknown_end(here: usize) -> usize {
    here.saturating_sub(768 << 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(n: usize) -> usize {
        if is_low() {
            return grow(|| count(n));
        }
        let frame = std::hint::black_box([n; 64]);
        if n == 0 { 0 } else { count(n - 1) + frame[0] / n }
    }

    #[test]
    fn grows_as_far_as_needed() {
        // More than one new stack, from a small one.
        let thread = std::thread::Builder::new().stack_size(512 << 10);
        assert_eq!(thread.spawn(|| count(300_000)).unwrap().join().unwrap(), 300_000);
    }

    #[test]
    fn keeps_the_cancel_flag_and_borrows() {
        let flag = Arc::new(AtomicBool::new(true));
        let _guard = QueryCancelGuard::enter(flag);
        let mut seen = false;
        grow(|| seen = crate::check_query_canceled().is_err());
        assert!(seen);
    }
}
