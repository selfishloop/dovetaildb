use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::time::Duration;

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

pub type Sqlite3 = c_void;
pub type Sqlite3Stmt = c_void;

pub const SQLITE_OK: c_int = 0;
pub const SQLITE_BUSY: c_int = 5;
pub const SQLITE_LOCKED: c_int = 6;
pub const SQLITE_ROW: c_int = 100;
pub const SQLITE_DONE: c_int = 101;
pub const SQLITE_TRANSIENT: isize = -1;

#[allow(dead_code)]
pub struct SqliteApi {
    pub libversion: unsafe extern "C" fn() -> *const c_char,
    pub open: unsafe extern "C" fn(*const c_char, *mut *mut Sqlite3) -> c_int,
    pub close: unsafe extern "C" fn(*mut Sqlite3) -> c_int,
    pub exec: unsafe extern "C" fn(
        *mut Sqlite3,
        *const c_char,
        *const c_void,
        *mut c_void,
        *mut *mut c_char,
    ) -> c_int,
    pub prepare_v2: unsafe extern "C" fn(
        *mut Sqlite3,
        *const c_char,
        c_int,
        *mut *mut Sqlite3Stmt,
        *mut *const c_char,
    ) -> c_int,
    pub bind_int64: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int, i64) -> c_int,
    pub bind_text: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int, *const c_char, c_int, isize) -> c_int,
    pub bind_blob: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int, *const c_void, c_int, isize) -> c_int,
    pub step: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
    pub reset: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
    pub clear_bindings: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
    pub finalize: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
    pub column_int64: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> i64,
    pub column_double: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> f64,
    pub column_text: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> *const u8,
    pub column_blob: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> *const u8,
    pub column_count: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
    pub column_bytes: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> c_int,
    pub errmsg: unsafe extern "C" fn(*mut Sqlite3) -> *const c_char,
    pub busy_timeout: unsafe extern "C" fn(*mut Sqlite3, c_int) -> c_int,
}

unsafe impl Send for SqliteApi {}
unsafe impl Sync for SqliteApi {}

impl SqliteApi {
    pub fn load_default() -> Option<Self> {
        for env_var in ["SQLITE3_LIB", "SQLITE3_DLL"] {
            if let Ok(env_path) = std::env::var(env_var) {
                if let Some(api) = Self::load(&env_path) {
                    return Some(api);
                }
            }
        }
        #[cfg(windows)]
        {
            let mut candidates: Vec<String> = Vec::new();
            if let Ok(la) = std::env::var("LOCALAPPDATA") {
                for py in ["Python314", "Python313", "Python312", "Python311"] {
                    candidates.push(format!(r"{}\Programs\Python\{}\DLLs\sqlite3.dll", la, py));
                }
            }
            candidates.extend([
                r"C:\Python313\DLLs\sqlite3.dll".into(),
                r"C:\Python312\DLLs\sqlite3.dll".into(),
                "sqlite3.dll".into(),
            ]);
            for p in &candidates {
                if let Some(api) = Self::load(p) {
                    return Some(api);
                }
            }
        }
        #[cfg(unix)]
        {
            for p in [
                "libsqlite3.so.0",
                "libsqlite3.so",
                "/usr/lib/x86_64-linux-gnu/libsqlite3.so.0",
                "/usr/lib64/libsqlite3.so.0",
                "libsqlite3.dylib",
            ] {
                if let Some(api) = Self::load(p) {
                    return Some(api);
                }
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
            let init: unsafe extern "C" fn() -> c_int = sym!("sqlite3_initialize");
            if init() != SQLITE_OK {
                return None;
            }
            Some(Self {
                libversion: sym!("sqlite3_libversion"),
                open: sym!("sqlite3_open"),
                close: sym!("sqlite3_close"),
                exec: sym!("sqlite3_exec"),
                prepare_v2: sym!("sqlite3_prepare_v2"),
                bind_int64: sym!("sqlite3_bind_int64"),
                bind_text: sym!("sqlite3_bind_text"),
                bind_blob: sym!("sqlite3_bind_blob"),
                step: sym!("sqlite3_step"),
                reset: sym!("sqlite3_reset"),
                clear_bindings: sym!("sqlite3_clear_bindings"),
                finalize: sym!("sqlite3_finalize"),
                column_int64: sym!("sqlite3_column_int64"),
                column_double: sym!("sqlite3_column_double"),
                column_text: sym!("sqlite3_column_text"),
                column_blob: sym!("sqlite3_column_blob"),
                column_count: sym!("sqlite3_column_count"),
                column_bytes: sym!("sqlite3_column_bytes"),
                errmsg: sym!("sqlite3_errmsg"),
                busy_timeout: sym!("sqlite3_busy_timeout"),
            })
        }
    }

    pub fn version(&self) -> String {
        unsafe {
            CStr::from_ptr((self.libversion)())
                .to_string_lossy()
                .into_owned()
        }
    }

    pub fn compile_options(&self) -> Vec<String> {
        unsafe {
            let cpath = CString::new(":memory:").unwrap();
            let mut db: *mut Sqlite3 = std::ptr::null_mut();
            if (self.open)(cpath.as_ptr(), &mut db) != SQLITE_OK {
                return Vec::new();
            }
            let stmt = self.prepare(db, "PRAGMA compile_options;");
            let mut opts = Vec::new();
            while (self.step)(stmt) == SQLITE_ROW {
                let p = (self.column_text)(stmt, 0);
                if !p.is_null() {
                    opts.push(CStr::from_ptr(p as *const c_char).to_string_lossy().into_owned());
                }
            }
            (self.finalize)(stmt);
            (self.close)(db);
            opts
        }
    }

    pub unsafe fn verify_integrity_ok(&self, db: *mut Sqlite3) {
        let stmt = self.prepare(db, "PRAGMA integrity_check;");
        assert_eq!((self.step)(stmt), SQLITE_ROW);
        let p = (self.column_text)(stmt, 0);
        let res = if !p.is_null() {
            CStr::from_ptr(p as *const c_char).to_string_lossy().into_owned()
        } else {
            String::new()
        };
        (self.finalize)(stmt);
        assert_eq!(res, "ok", "SQLite PRAGMA integrity_check failed: {}", res);
    }

    pub unsafe fn exec_sql_rc(&self, db: *mut Sqlite3, sql: &str) -> c_int {
        let csql = CString::new(sql).unwrap();
        let mut errmsg: *mut c_char = std::ptr::null_mut();
        (self.exec)(
            db,
            csql.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut errmsg,
        )
    }

    pub unsafe fn exec_sql(&self, db: *mut Sqlite3, sql: &str) {
        let csql = CString::new(sql).unwrap();
        for attempt in 0..200 {
            let mut errmsg: *mut c_char = std::ptr::null_mut();
            let rc = (self.exec)(
                db,
                csql.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut errmsg,
            );
            if rc == SQLITE_OK {
                return;
            }
            if (rc == SQLITE_BUSY || rc == SQLITE_LOCKED) && attempt < 199 {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            let msg = if !errmsg.is_null() {
                CStr::from_ptr(errmsg).to_string_lossy().into_owned()
            } else {
                CStr::from_ptr((self.errmsg)(db))
                    .to_string_lossy()
                    .into_owned()
            };
            panic!("sqlite3_exec failed ({}): {} | SQL: {}", rc, msg, sql);
        }
    }

    pub unsafe fn open_wal(
        &self,
        path: &str,
        sync_full: bool,
        cache_kib: i64,
        wal_autocheckpoint_pages: i64,
    ) -> *mut Sqlite3 {
        let page_size = crate::platform::harness_sqlite_page_size();
        let cpath = CString::new(path).unwrap();
        let mut db: *mut Sqlite3 = std::ptr::null_mut();
        assert_eq!((self.open)(cpath.as_ptr(), &mut db), SQLITE_OK);
        (self.busy_timeout)(db, 60_000);
        if page_size != 4096 {
            self.exec_sql(db, &format!("PRAGMA page_size={};", page_size));
        }
        self.exec_sql(db, "PRAGMA journal_mode=WAL;");
        self.exec_sql(
            db,
            if sync_full {
                "PRAGMA synchronous=FULL;"
            } else {
                "PRAGMA synchronous=NORMAL;"
            },
        );
        self.exec_sql(db, &format!("PRAGMA cache_size=-{};", cache_kib));
        self.exec_sql(
            db,
            &format!("PRAGMA wal_autocheckpoint={};", wal_autocheckpoint_pages),
        );
        self.exec_sql(db, "PRAGMA temp_store=MEMORY;");
        db
    }

    pub unsafe fn prepare(&self, db: *mut Sqlite3, sql: &str) -> *mut Sqlite3Stmt {
        let csql = CString::new(sql).unwrap();
        let mut stmt: *mut Sqlite3Stmt = std::ptr::null_mut();
        for attempt in 0..200 {
            let rc = (self.prepare_v2)(db, csql.as_ptr(), -1, &mut stmt, std::ptr::null_mut());
            if rc == SQLITE_OK {
                return stmt;
            }
            if (rc == SQLITE_BUSY || rc == SQLITE_LOCKED) && attempt < 199 {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            let msg = CStr::from_ptr((self.errmsg)(db))
                .to_string_lossy()
                .into_owned();
            panic!("sqlite3_prepare_v2 failed ({}): {} | SQL: {}", rc, msg, sql);
        }
        unreachable!()
    }
}
