//! The memory for the pages in the buffer pool.
//!
//! On Linux they have a region of their own. glibc gives freed memory back to the system only if nothing after it is
//! in use, so pages between the rows of queries would keep the memory of the largest query for good.

use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;

use crate::page::{Page, PAGE_SIZE};

/// Address space for all frames. The system gives memory to a page when it is first written.
pub(crate) struct FrameMemory {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    region: Option<NonNull<Page>>,
    frames: usize,
}

// SAFETY: Only an address. Each page is used by the one `PageBuffer` of its frame.
unsafe impl Send for FrameMemory {}
unsafe impl Sync for FrameMemory {}

/// The page of a frame.
pub(crate) struct PageBuffer {
    page: NonNull<Page>,
    /// It is a `Box`, not a part of the region.
    is_own: bool,
}

// SAFETY: It is the only one that points to its page, like a `Box`.
unsafe impl Send for PageBuffer {}
unsafe impl Sync for PageBuffer {}

impl FrameMemory {
    pub fn new(frames: usize) -> FrameMemory {
        FrameMemory { region: system::reserve(frames * PAGE_SIZE).map(NonNull::cast), frames }
    }

    /// The memory of a frame. What is in it does not matter.
    ///
    /// # Safety
    /// A frame must have no other buffer, and the buffer must be dropped before this memory.
    pub unsafe fn buffer(&self, frame: usize) -> PageBuffer {
        assert!(frame < self.frames);
        match self.region {
            // Any bytes are a page, and those of the region are zero in the beginning.
            Some(first) => PageBuffer { page: first.add(frame), is_own: false },
            None => PageBuffer { page: NonNull::from(Box::leak(Box::new(Page::new()))), is_own: true },
        }
    }
}

impl Drop for FrameMemory {
    fn drop(&mut self) {
        if let Some(region) = self.region {
            system::release(region.cast(), self.frames * PAGE_SIZE);
        }
    }
}

impl Deref for PageBuffer {
    type Target = Page;
    #[inline]
    fn deref(&self) -> &Page {
        // SAFETY: See `FrameMemory::buffer`.
        unsafe { self.page.as_ref() }
    }
}

impl DerefMut for PageBuffer {
    #[inline]
    fn deref_mut(&mut self) -> &mut Page {
        // SAFETY: See `FrameMemory::buffer`.
        unsafe { self.page.as_mut() }
    }
}

impl Drop for PageBuffer {
    fn drop(&mut self) {
        if self.is_own {
            // SAFETY: It comes from `Box::leak`.
            drop(unsafe { Box::from_raw(self.page.as_ptr()) });
        }
    }
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
mod system {
    use std::ffi::{c_int, c_void};
    use std::ptr::NonNull;

    extern "C" {
        fn mmap(address: *mut c_void, len: usize, protection: c_int, flags: c_int, file: c_int, offset: i64) -> *mut c_void;
        fn munmap(address: *mut c_void, len: usize) -> c_int;
        fn madvise(address: *mut c_void, len: usize, advice: c_int) -> c_int;
    }

    /// `None` if the system does not allow so much, then every page is allocated when it is needed.
    pub fn reserve(len: usize) -> Option<NonNull<c_void>> {
        const READ_WRITE: c_int = 1 | 2;
        const PRIVATE_ANONYMOUS_NORESERVE: c_int = 0x02 | 0x20 | 0x4000;
        const NOHUGEPAGE: c_int = 15;
        // SAFETY: A new region at any address, which nobody else knows.
        unsafe {
            let region = mmap(std::ptr::null_mut(), len, READ_WRITE, PRIVATE_ANONYMOUS_NORESERVE, -1, 0);
            if region as isize == -1 {
                return None;
            }
            // Else the first page of each part would take 2 MB. If the system knows no huge pages, this does nothing.
            madvise(region, len, NOHUGEPAGE);
            NonNull::new(region)
        }
    }

    pub fn release(region: NonNull<c_void>, len: usize) {
        // SAFETY: It comes from `reserve` with the same length, and all buffers are gone.
        unsafe { munmap(region.as_ptr(), len) };
    }
}

/// Windows gives back whatever is free, and macOS too.
#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
mod system {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    pub fn reserve(_: usize) -> Option<NonNull<c_void>> {
        None
    }

    pub fn release(_: NonNull<c_void>, _: usize) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_have_pages_of_their_own() {
        for memory in [FrameMemory::new(100), FrameMemory { region: None, frames: 100 }] {
            // SAFETY: Each frame once.
            let mut buffers: Vec<PageBuffer> = (0..100).map(|i| unsafe { memory.buffer(i) }).collect();
            assert!(buffers.iter().all(|b| b.data.iter().all(|b| *b == 0)));
            for (i, buffer) in buffers.iter_mut().enumerate() {
                buffer.data.fill(i as u8);
            }
            assert!(buffers.iter().enumerate().all(|(i, b)| b.data.iter().all(|b| *b == i as u8)));
        }
    }
}
