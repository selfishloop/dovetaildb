//! Gives memory back to the system after large queries.
//!
//! glibc returns only the end of its heaps by itself, so one small block that is still in use keeps
//! everything that a query has freed in front of it. Other allocators need no help.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

/// Less than this is left to the allocator.
const LARGE: usize = 16 << 20;
/// Returning memory may take one part in this many of the time at most.
const SHARE: u64 = 100;

/// What queries have taken since memory was returned last.
static TAKEN: AtomicUsize = AtomicUsize::new(0);
/// When it may be returned again, in microseconds since the first time.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// Tells that a query has kept about this much, which it frees at its end.
pub fn taken(bytes: usize) {
    // Small queries leave no trace, so that many threads do not share this number all the time.
    if bytes >= LARGE / 64 {
        TAKEN.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Called at the end of a statement.
#[inline]
pub fn give_back() {
    if TAKEN.load(Ordering::Relaxed) >= LARGE {
        trim();
    }
}

#[cold]
fn trim() {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(Instant::now);
    let now = start.elapsed().as_micros() as u64;
    let next = NEXT.load(Ordering::Relaxed);
    // One thread at a time.
    if now < next || NEXT.compare_exchange(next, u64::MAX, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    TAKEN.store(0, Ordering::Relaxed);
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: may be called at any time from any thread.
        unsafe { malloc_trim(0) };
    }
    let end = start.elapsed().as_micros() as u64;
    NEXT.store(end + (end - now) * SHARE, Ordering::Relaxed);
}
