//! Gives memory back to the system after large queries.
//!
//! glibc returns only the end of its heaps by itself, so one small block that is still in use keeps
//! everything that a query has freed in front of it. Other allocators need no help.

use std::alloc::{GlobalAlloc, Layout, System};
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
    large::give_back();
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

/// An allocator for programs that have the database inside: that of the system, but on Linux large blocks come
/// from the kernel and go back to it. glibc keeps them for later, separately for every thread. Here all threads
/// share a few.
///
/// ```
/// #[global_allocator]
/// static MEMORY: dovetail_common::memory::Memory = dovetail_common::memory::Memory;
/// ```
pub struct Memory;

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod large {
    use std::alloc::Layout;
    use std::cell::UnsafeCell;
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Smaller blocks are left to the allocator of the system.
    const LEAST: usize = 1 << 20;
    /// Mappings begin at a page of at least this size on every machine.
    const PAGE: usize = 4 << 10;
    /// The largest page that there is, so that lengths are whole pages.
    const UNIT: usize = 64 << 10;

    const READ_WRITE: i32 = 1 | 2;
    const PRIVATE_ANONYMOUS: i32 = 2 | 0x20;
    const MAY_MOVE: i32 = 1;

    extern "C" {
        fn mmap(at: *mut c_void, len: usize, protection: i32, flags: i32, file: i32, offset: i64) -> *mut c_void;
        fn munmap(at: *mut c_void, len: usize) -> i32;
        fn mremap(at: *mut c_void, old_len: usize, new_len: usize, flags: i32, ...) -> *mut c_void;
    }

    /// The size alone says where a block came from, since it is known again when the block is freed.
    #[inline]
    pub fn is_large(size: usize, align: usize) -> bool {
        size >= LEAST && align <= PAGE
    }

    /// A layout is never larger than `isize::MAX`, so this cannot overflow.
    fn whole(size: usize) -> usize {
        size.next_multiple_of(UNIT)
    }

    /// Freed blocks that are used again, since the first use of fresh memory is slow.
    struct Kept {
        is_busy: AtomicBool,
        /// Where they are and how long. Free places have the length 0.
        blocks: UnsafeCell<[(usize, usize); 8]>,
    }

    // SAFETY: only whoever has set `is_busy` uses the blocks.
    unsafe impl Sync for Kept {}

    static KEPT: Kept = Kept { is_busy: AtomicBool::new(false), blocks: UnsafeCell::new([(0, 0); 8]) };

    /// The length of all that are kept together.
    const MOST_KEPT: usize = 8 << 20;

    impl Kept {
        /// `None` if another thread is here. Nobody waits for it, since there is always the kernel.
        /// `run` must not allocate.
        fn with<R>(&self, run: impl FnOnce(&mut [(usize, usize); 8]) -> R) -> Option<R> {
            if self.is_busy.swap(true, Ordering::Acquire) {
                return None;
            }
            // SAFETY: no other thread is here.
            let result = run(unsafe { &mut *self.blocks.get() });
            self.is_busy.store(false, Ordering::Release);
            Some(result)
        }

        /// The block whose length is nearest to this one.
        fn take(&self, len: usize) -> Option<(usize, usize)> {
            self.with(|blocks| {
                let best = blocks.iter_mut().filter(|b| b.1 > 0).min_by_key(|b| b.1.abs_diff(len))?;
                Some(std::mem::take(best))
            })?
        }

        fn add(&self, at: usize, len: usize) -> bool {
            let add = |blocks: &mut [(usize, usize); 8]| {
                let sum: usize = blocks.iter().map(|b| b.1).sum();
                let Some(free) = blocks.iter_mut().find(|b| b.1 == 0).filter(|_| sum + len <= MOST_KEPT) else { return false };
                *free = (at, len);
                true
            };
            len <= MOST_KEPT && self.with(add) == Some(true)
        }
    }

    /// Gives the blocks that are kept to the kernel.
    pub fn give_back() {
        for (at, len) in KEPT.with(std::mem::take).into_iter().flatten().filter(|b| b.1 > 0) {
            // SAFETY: nobody uses the block anymore.
            unsafe { munmap(at as *mut c_void, len) };
        }
    }

    fn checked(at: *mut c_void) -> *mut u8 {
        if at as isize == -1 { null_mut() } else { at.cast() }
    }

    pub fn alloc(layout: Layout) -> *mut u8 {
        let len = whole(layout.size());
        match KEPT.take(len) {
            Some((at, old)) if old == len => at as *mut u8,
            Some((at, old)) => {
                // SAFETY: the block is a mapping of this length that nobody uses.
                let new = checked(unsafe { mremap(at as *mut c_void, old, len, MAY_MOVE) });
                if new.is_null() {
                    // SAFETY: as before, it is still there.
                    unsafe { munmap(at as *mut c_void, old) };
                    return alloc_zeroed(layout);
                }
                new
            }
            None => alloc_zeroed(layout),
        }
    }

    pub fn alloc_zeroed(layout: Layout) -> *mut u8 {
        // SAFETY: a new mapping touches nothing that exists.
        checked(unsafe { mmap(null_mut(), whole(layout.size()), READ_WRITE, PRIVATE_ANONYMOUS, -1, 0) })
    }

    /// # Safety
    /// `at` must come from [`alloc`] or [`realloc`] with the size of `layout`.
    pub unsafe fn free(at: *mut u8, layout: Layout) {
        let len = whole(layout.size());
        if !KEPT.add(at as usize, len) {
            munmap(at.cast(), len);
        }
    }

    /// # Safety
    /// As for [`free`]. `new_size` must be large too.
    pub unsafe fn realloc(at: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let (old, new) = (whole(layout.size()), whole(new_size));
        if old == new {
            return at;
        }
        checked(mremap(at.cast(), old, new, MAY_MOVE))
    }
}

/// Everything is left to the allocator of the system.
#[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
mod large {
    use std::alloc::{GlobalAlloc, Layout, System};

    #[inline]
    pub fn is_large(_: usize, _: usize) -> bool {
        false
    }

    pub fn give_back() {}

    pub fn alloc(layout: Layout) -> *mut u8 {
        // SAFETY: never called, and blocks of any size but 0 are allowed.
        unsafe { System.alloc(layout) }
    }

    pub fn alloc_zeroed(layout: Layout) -> *mut u8 {
        // SAFETY: as before.
        unsafe { System.alloc_zeroed(layout) }
    }

    /// # Safety
    /// As for [`System`].
    pub unsafe fn free(at: *mut u8, layout: Layout) {
        System.dealloc(at, layout)
    }

    /// # Safety
    /// As for [`System`].
    pub unsafe fn realloc(at: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        System.realloc(at, layout, new_size)
    }
}

// SAFETY: `is_large` gives the same answer for a block when it is made and when it is freed, so that every
// block goes back to where it came from.
unsafe impl GlobalAlloc for Memory {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if large::is_large(layout.size(), layout.align()) { large::alloc(layout) } else { System.alloc(layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if large::is_large(layout.size(), layout.align()) { large::alloc_zeroed(layout) } else { System.alloc_zeroed(layout) }
    }

    #[inline]
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        if large::is_large(layout.size(), layout.align()) { large::free(at, layout) } else { System.dealloc(at, layout) }
    }

    #[inline]
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        match (large::is_large(layout.size(), layout.align()), large::is_large(new_size, layout.align())) {
            (false, false) => System.realloc(at, layout, new_size),
            (true, true) => large::realloc(at, layout, new_size),
            _ => {
                let new = self.alloc(Layout::from_size_align_unchecked(new_size, layout.align()));
                if !new.is_null() {
                    std::ptr::copy_nonoverlapping(at, new, layout.size().min(new_size));
                    self.dealloc(at, layout);
                }
                new
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blocks keep what is in them when they grow and shrink across the limit.
    #[test]
    fn blocks_of_all_sizes() {
        for align in [1, 16, 4096, 8192] {
            let sizes = [1, 100, 70_000, (1 << 20) - 1, 1 << 20, (1 << 20) + 1, 3 << 20, 40 << 20, 5 << 20, 1 << 20, 1000, 7 << 20, 9];
            let layout = |size| Layout::from_size_align(size, align).unwrap();
            // SAFETY: every block is used and freed with its own layout.
            unsafe {
                let mut at = Memory.alloc_zeroed(layout(1));
                let mut size = 1;
                for new in sizes {
                    at = Memory.realloc(at, layout(size), new);
                    assert!(!at.is_null() && at as usize % align == 0);
                    let kept = size.min(new);
                    assert!(size == 1 || (0..kept).step_by(997).all(|i| *at.add(i) == (i % 251) as u8), "{size} -> {new}");
                    (0..new).for_each(|i| at.add(i).write((i % 251) as u8));
                    size = new;
                }
                Memory.dealloc(at, layout(size));
                // The one before is used again, but not for this.
                let zero = Memory.alloc_zeroed(layout(2 << 20));
                assert!((0..2 << 20).all(|i| *zero.add(i) == 0));
                Memory.dealloc(zero, layout(2 << 20));
            }
        }
    }

    /// No two threads get the same block.
    #[test]
    fn blocks_of_many_threads() {
        std::thread::scope(|scope| {
            for thread in 0..8usize {
                scope.spawn(move || {
                    for i in 0..400 {
                        let size = (1 + (i * 7 + thread) % 5) << 19;
                        let layout = Layout::from_size_align(size, 8).unwrap();
                        // SAFETY: the block is used and freed with its own layout.
                        unsafe {
                            let at = Memory.alloc(layout).cast::<usize>();
                            let places = || (0..size / 8).step_by(4096).map(|i| at.add(i));
                            places().for_each(|at| at.write(thread));
                            std::thread::yield_now();
                            assert!(places().all(|at| at.read() == thread));
                            Memory.dealloc(at.cast(), layout);
                        }
                        if i % 50 == 0 {
                            large::give_back();
                        }
                    }
                });
            }
        });
    }
}
