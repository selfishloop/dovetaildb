use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use dovetail_common::Result;

/// OS-level advisory/mandatory file lock guarding a DovetailDB database file
/// against concurrent multi-process (or accidental double-open) write corruption.
///
/// - On Windows: uses Win32 `LockFileEx` (`LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY`).
/// - On Unix: uses `flock` (`LOCK_EX | LOCK_NB`).
/// - Automatically released on `Drop` or immediately by the OS kernel if the process crashes.
pub struct FileLock {
    path: PathBuf,
    file: File,
}

impl FileLock {
    /// Derives the lock file path (`<db_path>.lock`) for a database file.
    pub fn lock_path_for(db_path: &Path) -> PathBuf {
        let mut s = db_path.as_os_str().to_os_string();
        s.push(".lock");
        PathBuf::from(s)
    }

    /// Acquires a non-blocking exclusive OS file lock on `lock_path`.
    /// Returns `DovetailError::TxnAborted` if another process or open `Database` handle holds it.
    pub fn acquire_exclusive(lock_path: impl AsRef<Path>) -> Result<Self> {
        let path = lock_path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)?;

        lock_file_os(&file, true)?;
        Ok(Self { path, file })
    }

    /// Acquires a non-blocking shared OS file lock (for read-only readers).
    pub fn acquire_shared(lock_path: impl AsRef<Path>) -> Result<Self> {
        let path = lock_path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)?;

        lock_file_os(&file, false)?;
        Ok(Self { path, file })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = unlock_file_os(&self.file);
    }
}

#[cfg(windows)]
mod os_impl {
    use std::fs::File;
    use std::os::windows::io::AsRawHandle;

    use dovetail_common::{DovetailError, Result};

    const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: *mut core::ffi::c_void,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            h_file: *mut core::ffi::c_void,
            dw_flags: u32,
            dw_reserved: u32,
            n_number_of_bytes_to_lock_low: u32,
            n_number_of_bytes_to_lock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;

        fn UnlockFileEx(
            h_file: *mut core::ffi::c_void,
            dw_reserved: u32,
            n_number_of_bytes_to_unlock_low: u32,
            n_number_of_bytes_to_unlock_high: u32,
            lp_overlapped: *mut Overlapped,
        ) -> i32;
    }

    pub fn lock_file_os(file: &File, exclusive: bool) -> Result<()> {
        let flags = if exclusive {
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY
        } else {
            LOCKFILE_FAIL_IMMEDIATELY
        };
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: core::ptr::null_mut(),
        };
        let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut ov) };
        if ok == 0 {
            return Err(DovetailError::TxnAborted(
                "Database file is already locked by another process or handle".into(),
            ));
        }
        Ok(())
    }

    pub fn unlock_file_os(file: &File) -> Result<()> {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: core::ptr::null_mut(),
        };
        unsafe {
            UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut ov);
        }
        Ok(())
    }
}

#[cfg(unix)]
mod os_impl {
    use std::fs::File;
    use std::os::unix::io::AsRawFd;

    use dovetail_common::{DovetailError, Result};

    const LOCK_SH: i32 = 1;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const LOCK_UN: i32 = 8;

    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    pub fn lock_file_os(file: &File, exclusive: bool) -> Result<()> {
        let op = if exclusive { LOCK_EX | LOCK_NB } else { LOCK_SH | LOCK_NB };
        let rc = unsafe { flock(file.as_raw_fd(), op) };
        if rc != 0 {
            return Err(DovetailError::TxnAborted(
                "Database file is already locked by another process or handle".into(),
            ));
        }
        Ok(())
    }

    pub fn unlock_file_os(file: &File) -> Result<()> {
        unsafe {
            flock(file.as_raw_fd(), LOCK_UN);
        }
        Ok(())
    }
}

use os_impl::{lock_file_os, unlock_file_os};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_os_file_lock_blocks_concurrent_opener_and_releases_on_drop() {
        let mut p = std::env::temp_dir();
        p.push(format!("dovetail_locktest_{}.lock", std::process::id()));
        let _ = std::fs::remove_file(&p);

        {
            let _lock1 = FileLock::acquire_exclusive(&p).unwrap();
            // Second exclusive open MUST fail immediately while _lock1 is held!
            let err = FileLock::acquire_exclusive(&p);
            assert!(err.is_err(), "Second exclusive lock must fail");
            // Shared open MUST also fail while exclusive lock is held!
            let err_sh = FileLock::acquire_shared(&p);
            assert!(err_sh.is_err(), "Shared lock must fail while exclusive lock is held");
        }

        // After Drop, re-acquiring succeeds immediately!
        let _lock2 = FileLock::acquire_exclusive(&p).unwrap();
        drop(_lock2);
        let _ = std::fs::remove_file(&p);
    }
}
