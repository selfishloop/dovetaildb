use std::ffi::{c_char, c_int, c_void, CStr, CString};

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(lpLibFileName: *const c_char) -> *mut c_void;
    fn GetProcAddress(hModule: *mut c_void, lpProcName: *const c_char) -> *const c_void;
}

#[cfg(unix)]
extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

pub type DtDb = c_void;
pub type DtStmt = c_void;

pub const DT_OK: c_int = 0;
pub const DT_ROW: c_int = 100;
pub const DT_DONE: c_int = 101;

#[allow(dead_code)]
pub struct DovetailCApi {
    pub version: unsafe extern "C" fn() -> *const c_char,
    pub open_with_options:
        unsafe extern "C" fn(*const c_char, usize, c_int, *mut *mut DtDb) -> c_int,
    pub close: unsafe extern "C" fn(*mut DtDb) -> c_int,
    pub exec: unsafe extern "C" fn(*mut DtDb, *const c_char, *mut u64) -> c_int,
    pub prepare: unsafe extern "C" fn(*mut DtDb, *const c_char, *mut *mut DtStmt) -> c_int,
    pub bind_int64: unsafe extern "C" fn(*mut DtStmt, c_int, i64) -> c_int,
    pub bind_text: unsafe extern "C" fn(*mut DtStmt, c_int, *const c_char, usize) -> c_int,
    pub step: unsafe extern "C" fn(*mut DtStmt) -> c_int,
    pub reset: unsafe extern "C" fn(*mut DtStmt) -> c_int,
    pub finalize: unsafe extern "C" fn(*mut DtStmt) -> c_int,
    pub column_int64: unsafe extern "C" fn(*mut DtStmt, c_int) -> i64,
    pub column_text: unsafe extern "C" fn(*mut DtStmt, c_int, *mut usize) -> *const c_char,
    pub checkpoint: unsafe extern "C" fn(*mut DtDb) -> c_int,
    pub last_error: unsafe extern "C" fn(*mut DtDb) -> *const c_char,
}

unsafe impl Send for DovetailCApi {}
unsafe impl Sync for DovetailCApi {}

impl DovetailCApi {
    pub fn load_default() -> Option<Self> {
        if let Ok(env_path) = std::env::var("DOVETAIL_FFI_LIB") {
            if let Some(api) = Self::load(&env_path) {
                return Some(api);
            }
        }
        let mut candidates: Vec<String> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                // target/release/examples/bench_harness -> target/release/
                if let Some(parent) = dir.parent() {
                    #[cfg(windows)]
                    candidates.push(parent.join("dovetail_ffi.dll").to_string_lossy().into_owned());
                    #[cfg(target_os = "linux")]
                    candidates.push(parent.join("libdovetail_ffi.so").to_string_lossy().into_owned());
                    #[cfg(target_os = "macos")]
                    candidates.push(parent.join("libdovetail_ffi.dylib").to_string_lossy().into_owned());
                }
                #[cfg(windows)]
                candidates.push(dir.join("dovetail_ffi.dll").to_string_lossy().into_owned());
                #[cfg(target_os = "linux")]
                candidates.push(dir.join("libdovetail_ffi.so").to_string_lossy().into_owned());
            }
        }
        #[cfg(windows)]
        candidates.extend([
            "target/release/dovetail_ffi.dll".into(),
            "target/debug/dovetail_ffi.dll".into(),
            "dovetail_ffi.dll".into(),
        ]);
        #[cfg(target_os = "linux")]
        candidates.extend([
            "target/release/libdovetail_ffi.so".into(),
            "target/debug/libdovetail_ffi.so".into(),
            "libdovetail_ffi.so".into(),
        ]);
        for p in &candidates {
            if let Some(api) = Self::load(p) {
                return Some(api);
            }
        }
        None
    }

    pub fn load(path: &str) -> Option<Self> {
        unsafe {
            let cpath = CString::new(path).ok()?;
            #[cfg(windows)]
            let h = LoadLibraryA(cpath.as_ptr());
            #[cfg(unix)]
            let h = dlopen(cpath.as_ptr(), 2 /* RTLD_NOW */);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal) => {{
                    let cname = CString::new($name).ok()?;
                    #[cfg(windows)]
                    let p = GetProcAddress(h, cname.as_ptr());
                    #[cfg(unix)]
                    let p = dlsym(h, cname.as_ptr()) as *const c_void;
                    if p.is_null() {
                        return None;
                    }
                    std::mem::transmute(p)
                }};
            }
            Some(Self {
                version: sym!("dt_version"),
                open_with_options: sym!("dt_open_with_options"),
                close: sym!("dt_close"),
                exec: sym!("dt_exec"),
                prepare: sym!("dt_prepare"),
                bind_int64: sym!("dt_bind_int64"),
                bind_text: sym!("dt_bind_text"),
                step: sym!("dt_step"),
                reset: sym!("dt_reset"),
                finalize: sym!("dt_finalize"),
                column_int64: sym!("dt_column_int64"),
                column_text: sym!("dt_column_text"),
                checkpoint: sym!("dt_checkpoint"),
                last_error: sym!("dt_last_error"),
            })
        }
    }

    pub unsafe fn exec_sql(&self, db: *mut DtDb, sql: &str) {
        let csql = CString::new(sql).unwrap();
        let rc = (self.exec)(db, csql.as_ptr(), std::ptr::null_mut());
        if rc != DT_OK {
            let msg = CStr::from_ptr((self.last_error)(db))
                .to_string_lossy()
                .into_owned();
            panic!("dt_exec failed ({}): {} | SQL: {}", rc, msg, sql);
        }
    }

    pub unsafe fn prepare_sql(&self, db: *mut DtDb, sql: &str) -> *mut DtStmt {
        let csql = CString::new(sql).unwrap();
        let mut stmt: *mut DtStmt = std::ptr::null_mut();
        let rc = (self.prepare)(db, csql.as_ptr(), &mut stmt);
        if rc != DT_OK || stmt.is_null() {
            let msg = CStr::from_ptr((self.last_error)(db))
                .to_string_lossy()
                .into_owned();
            panic!("dt_prepare failed ({}): {} | SQL: {}", rc, msg, sql);
        }
        stmt
    }
}
