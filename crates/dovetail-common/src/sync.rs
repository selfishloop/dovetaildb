//! Makes written file data durable, and lets jobs take turns.

use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Like a mutex without a value, but another thread may give the turn back.
#[derive(Default)]
pub struct Turn {
    is_taken: Mutex<bool>,
    waiting: AtomicUsize,
    ended: Condvar,
}

/// Gives the turn back when it is dropped.
pub struct TurnGuard(Arc<Turn>);

impl Turn {
    pub fn take(self: &Arc<Self>) -> TurnGuard {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let is_taken = self.is_taken.lock().unwrap();
        *self.ended.wait_while(is_taken, |taken| *taken).unwrap() = true;
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        TurnGuard(self.clone())
    }

    pub fn try_take(self: &Arc<Self>) -> Option<TurnGuard> {
        let was_taken = std::mem::replace(&mut *self.is_taken.lock().unwrap(), true);
        (!was_taken).then(|| TurnGuard(self.clone()))
    }

    /// Whether somebody waits for the turn.
    pub fn is_awaited(&self) -> bool {
        self.waiting.load(Ordering::SeqCst) > 0
    }
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        *self.0.is_taken.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.0.ended.notify_one();
    }
}

/// Like `File::sync_data`, but on Windows without writing file metadata that is not needed to read
/// the data back, such as the time of the last write. The cache of the disk is flushed as well.
#[cfg(not(windows))]
pub fn sync_file_data(file: &File) -> io::Result<()> {
    file.sync_data()
}

/// Like `File::sync_data`, but on Windows without writing file metadata that is not needed to read
/// the data back, such as the time of the last write. The cache of the disk is flushed as well.
#[cfg(windows)]
pub fn sync_file_data(file: &File) -> io::Result<()> {
    use core::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct IoStatusBlock {
        status: usize,
        information: usize,
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtFlushBuffersFileEx(
            file_handle: *mut c_void,
            flags: u32,
            parameters: *mut c_void,
            parameters_size: u32,
            io_status_block: *mut IoStatusBlock,
        ) -> i32;
        fn RtlNtStatusToDosError(status: i32) -> u32;
    }

    const FLUSH_FLAGS_FILE_DATA_SYNC_ONLY: u32 = 4;
    const STATUS_NOT_IMPLEMENTED: i32 = 0xC000_0002_u32 as i32;
    const STATUS_INVALID_PARAMETER: i32 = 0xC000_000D_u32 as i32;
    const STATUS_INVALID_DEVICE_REQUEST: i32 = 0xC000_0010_u32 as i32;
    const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BB_u32 as i32;

    let mut io_status = IoStatusBlock { status: 0, information: 0 };
    // SAFETY: the handle is open while `file` is borrowed, and opened for synchronous I/O, so the
    // call has finished with `io_status` when it returns.
    let status = unsafe {
        NtFlushBuffersFileEx(
            file.as_raw_handle().cast(),
            FLUSH_FLAGS_FILE_DATA_SYNC_ONLY,
            std::ptr::null_mut(),
            0,
            &mut io_status,
        )
    };
    match status {
        0.. => Ok(()),
        // Only NTFS knows the flag. Nothing was written, so a full sync can still do it.
        STATUS_NOT_IMPLEMENTED
        | STATUS_INVALID_PARAMETER
        | STATUS_INVALID_DEVICE_REQUEST
        | STATUS_NOT_SUPPORTED => file.sync_data(),
        // Not tried again: after a failed write, a second sync may succeed without the data.
        // SAFETY: converts a number.
        _ => Err(io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};

    #[test]
    fn syncs_data_and_reports_errors() {
        let path = std::env::temp_dir().join(format!("dt_sync_{}", std::process::id()));
        let mut file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(100_000).unwrap();
        file.write_all(b"record").unwrap();
        sync_file_data(&file).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut read = [0u8; 6];
        file.read_exact(&mut read).unwrap();
        assert_eq!(&read, b"record");
        // Windows does not sync files that are open for reading only.
        #[cfg(windows)]
        assert_eq!(
            sync_file_data(&File::open(&path).unwrap()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(file);
        std::fs::remove_file(&path).unwrap();
    }
}
