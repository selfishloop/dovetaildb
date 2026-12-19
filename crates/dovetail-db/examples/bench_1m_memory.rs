use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use dovetail_common::{Value, ValueRef};
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_wal::SyncMode;

const ROW_COUNT: i64 = 1_000_000;
const BATCH_SIZE: i64 = 4096;

#[cfg(windows)]
mod proc_mem {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    pub fn current_process_memory() -> (usize, usize, usize) {
        let mut c = ProcessMemoryCountersEx::default();
        c.cb = std::mem::size_of::<ProcessMemoryCountersEx>() as u32;
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        if ok != 0 {
            (c.working_set_size, c.peak_working_set_size, c.private_usage)
        } else {
            (0, 0, 0)
        }
    }
}

#[cfg(unix)]
mod proc_mem {
    pub fn current_process_memory() -> (usize, usize, usize) {
        let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
            return (0, 0, 0);
        };
        let mut rss = 0usize;
        let mut hwm = 0usize;
        let mut anon = 0usize;
        for line in status.lines() {
            let parse_kb = |s: &str| -> usize {
                s.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0)
                    * 1024
            };
            if line.starts_with("VmRSS:") {
                rss = parse_kb(line);
            } else if line.starts_with("VmHWM:") {
                hwm = parse_kb(line);
            } else if line.starts_with("RssAnon:") {
                anon = parse_kb(line);
            }
        }
        (rss, hwm, anon)
    }
}

mod sqlite_ffi {
    use super::*;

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
    pub const SQLITE_ROW: c_int = 100;
    pub const SQLITE_DONE: c_int = 101;
    pub const SQLITE_TRANSIENT: isize = -1;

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
        pub bind_text: unsafe extern "C" fn(
            *mut Sqlite3Stmt,
            c_int,
            *const c_char,
            c_int,
            isize,
        ) -> c_int,
        pub step: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
        pub reset: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
        pub finalize: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
        pub column_int64: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> i64,
        pub column_text: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> *const u8,
        pub column_bytes: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> c_int,
        pub errmsg: unsafe extern "C" fn(*mut Sqlite3) -> *const c_char,
    }

    impl SqliteApi {
        pub fn load_default() -> Option<Self> {
            if let Ok(env_path) = std::env::var("SQLITE3_DLL") {
                if let Some(api) = Self::load(&env_path) {
                    return Some(api);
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
                    r"C:\Users\Serkan\AppData\Local\Programs\Python\Python312\DLLs\sqlite3.dll"
                        .into(),
                    r"C:\Python313\DLLs\sqlite3.dll".into(),
                    r"C:\Python312\DLLs\sqlite3.dll".into(),
                    "sqlite3.dll".into(),
                ]);
                for path in &candidates {
                    if let Some(api) = Self::load(path) {
                        return Some(api);
                    }
                }
            }
            #[cfg(unix)]
            {
                for path in ["libsqlite3.so.0", "libsqlite3.so", "libsqlite3.dylib"] {
                    if let Some(api) = Self::load(path) {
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
                let h = dlopen(cpath.as_ptr(), 2);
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
                assert_eq!(init(), SQLITE_OK, "sqlite3_initialize failed");
                Some(Self {
                    libversion: sym!("sqlite3_libversion"),
                    open: sym!("sqlite3_open"),
                    close: sym!("sqlite3_close"),
                    exec: sym!("sqlite3_exec"),
                    prepare_v2: sym!("sqlite3_prepare_v2"),
                    bind_int64: sym!("sqlite3_bind_int64"),
                    bind_text: sym!("sqlite3_bind_text"),
                    step: sym!("sqlite3_step"),
                    reset: sym!("sqlite3_reset"),
                    finalize: sym!("sqlite3_finalize"),
                    column_int64: sym!("sqlite3_column_int64"),
                    column_text: sym!("sqlite3_column_text"),
                    column_bytes: sym!("sqlite3_column_bytes"),
                    errmsg: sym!("sqlite3_errmsg"),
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

        pub unsafe fn exec_sql(&self, db: *mut Sqlite3, sql: &str) {
            let csql = CString::new(sql).unwrap();
            let mut errmsg: *mut c_char = std::ptr::null_mut();
            let rc = (self.exec)(
                db,
                csql.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut errmsg,
            );
            if rc != SQLITE_OK {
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

        pub unsafe fn open_wal(&self, path: &str, cache_kib: i64) -> *mut Sqlite3 {
            let cpath = CString::new(path).unwrap();
            let mut db: *mut Sqlite3 = std::ptr::null_mut();
            assert_eq!((self.open)(cpath.as_ptr(), &mut db), SQLITE_OK);
            self.exec_sql(db, "PRAGMA journal_mode=WAL;");
            self.exec_sql(db, "PRAGMA synchronous=NORMAL;");
            self.exec_sql(db, &format!("PRAGMA cache_size=-{};", cache_kib));
            self.exec_sql(db, "PRAGMA temp_store=MEMORY;");
            db
        }

        pub unsafe fn prepare(&self, db: *mut Sqlite3, sql: &str) -> *mut Sqlite3Stmt {
            let csql = CString::new(sql).unwrap();
            let mut stmt: *mut Sqlite3Stmt = std::ptr::null_mut();
            let rc = (self.prepare_v2)(db, csql.as_ptr(), -1, &mut stmt, std::ptr::null_mut());
            assert_eq!(rc, SQLITE_OK, "sqlite3_prepare_v2 failed: {}", sql);
            stmt
        }
    }
}

fn total_disk_bytes(base: &Path) -> u64 {
    let mut total = 0u64;
    for suffix in ["", ".dtwal", ".dtdwb", ".lock", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{}", base.display(), suffix));
        if let Ok(m) = std::fs::metadata(&p) {
            total += m.len();
        }
    }
    total
}

fn cleanup_db(base: &Path) {
    for suffix in ["", ".dtwal", ".dtdwb", ".lock", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{}", base.display(), suffix));
    }
}

#[inline]
fn row_user_id(i: i64) -> i64 {
    (i * 17) % 100_000
}

#[inline]
fn row_score(i: i64) -> i64 {
    (i * 73) % 10_000
}

#[inline]
fn row_status(i: i64) -> &'static str {
    if i % 2 == 0 {
        "ACTIVE"
    } else {
        "PAUSED"
    }
}

#[inline]
fn row_payload(i: i64) -> String {
    format!("user_event_payload_record_{:08}_region_eu_central", i)
}

fn expected_checksums() -> (i64, u64) {
    let mut num_sum = 0i64;
    let mut text_bytes = 0u64;
    for i in 1..=ROW_COUNT {
        num_sum = num_sum.wrapping_add(i).wrapping_add(row_user_id(i)).wrapping_add(row_score(i));
        text_bytes += 6 + 52; // "ACTIVE"/"PAUSED" (6) + 52-byte payload
    }
    (num_sum, text_bytes)
}

fn expected_score_sum() -> i64 {
    let mut s = 0i64;
    for i in 1..=ROW_COUNT {
        s += row_score(i);
    }
    s
}

fn print_metric(label: &str, elapsed_ms: f64, rows: u64, disk_bytes: u64) {
    let (live_rss, peak_rss, priv_bytes) = proc_mem::current_process_memory();
    println!(
        "METRIC|{}|{:.2}|{}|{}|{}|{}|{}",
        label, elapsed_ms, rows, disk_bytes, live_rss, peak_rss, priv_bytes
    );
}

fn run_worker(mode: &str, db_path: &Path) {
    let (exp_num_sum, exp_text_bytes) = expected_checksums();
    let exp_score_sum = expected_score_sum();

    match mode {
        // ---- Phase 1: Strictly identical SQL INSERT (BEGIN + 4096 prepared INSERT + COMMIT) ----
        "dt_sql_insert_1m_64m" => {
            cleanup_db(db_path);
            let t0 = Instant::now();
            let opts = DatabaseOptions {
                buffer_pool_pages: 4096, // 64 MiB
                sync_mode: SyncMode::Normal,
                wal_checkpoint_threshold_bytes: 0,
                ..DatabaseOptions::default()
            };
            let db = Arc::new(Database::open(db_path, opts).unwrap());
            let mut conn = Connection::new(db.clone());
            conn.execute_sql(
                "CREATE TABLE items (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL, score BIGINT NOT NULL, status TEXT NOT NULL, payload TEXT NOT NULL)",
            )
            .unwrap();
            let stmt = db
                .prepare("INSERT INTO items VALUES ($1, $2, $3, $4, $5)")
                .unwrap();
            let mut i = 1i64;
            let mut params = vec![Value::Null; 5];
            while i <= ROW_COUNT {
                conn.begin().unwrap();
                let end = (i + BATCH_SIZE - 1).min(ROW_COUNT);
                for id in i..=end {
                    params[0] = Value::Int64(id);
                    params[1] = Value::Int64(row_user_id(id));
                    params[2] = Value::Int64(row_score(id));
                    params[3] = Value::Text(row_status(id).into());
                    params[4] = Value::Text(row_payload(id));
                    conn.execute_prepared(&stmt, &params).unwrap();
                }
                conn.commit().unwrap();
                i = end + 1;
            }
            db.checkpoint().unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            print_metric(mode, elapsed_ms, ROW_COUNT as u64, total_disk_bytes(db_path));
            drop(conn);
            drop(db);
        }

        "sq_sql_insert_1m_64m" => {
            cleanup_db(db_path);
            let api = sqlite_ffi::SqliteApi::load_default().expect("sqlite3 library not found");
            let t0 = Instant::now();
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), 65536);
                api.exec_sql(
                    db,
                    "CREATE TABLE items (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, score INTEGER NOT NULL, status TEXT NOT NULL, payload TEXT NOT NULL);",
                );
                let stmt = api.prepare(db, "INSERT INTO items VALUES (?1, ?2, ?3, ?4, ?5);");
                let mut i = 1i64;
                while i <= ROW_COUNT {
                    api.exec_sql(db, "BEGIN;");
                    let end = (i + BATCH_SIZE - 1).min(ROW_COUNT);
                    for id in i..=end {
                        let st = row_status(id);
                        let pl = row_payload(id);
                        (api.bind_int64)(stmt, 1, id);
                        (api.bind_int64)(stmt, 2, row_user_id(id));
                        (api.bind_int64)(stmt, 3, row_score(id));
                        (api.bind_text)(
                            stmt,
                            4,
                            st.as_ptr() as *const c_char,
                            st.len() as c_int,
                            sqlite_ffi::SQLITE_TRANSIENT,
                        );
                        (api.bind_text)(
                            stmt,
                            5,
                            pl.as_ptr() as *const c_char,
                            pl.len() as c_int,
                            sqlite_ffi::SQLITE_TRANSIENT,
                        );
                        assert_eq!((api.step)(stmt), sqlite_ffi::SQLITE_DONE);
                        (api.reset)(stmt);
                    }
                    api.exec_sql(db, "COMMIT;");
                    i = end + 1;
                }
                (api.finalize)(stmt);
                api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                print_metric(mode, elapsed_ms, ROW_COUNT as u64, total_disk_bytes(db_path));
                (api.close)(db);
            }
        }

        // ---- Phase 2: Strictly paired SQL SELECT * (all 5 columns read & verified) ----
        "dt_sql_select_all_64m" | "dt_sql_select_all_16m" => {
            let pages = if mode.ends_with("16m") { 1024 } else { 4096 };
            let opts = DatabaseOptions {
                buffer_pool_pages: pages,
                sync_mode: SyncMode::Normal,
                wal_checkpoint_threshold_bytes: 0,
                ..DatabaseOptions::default()
            };
            let db = Database::open(db_path, opts).unwrap();
            let stmt = db
                .prepare("SELECT id, user_id, score, status, payload FROM items")
                .unwrap();
            let t0 = Instant::now();
            let mut rows = 0u64;
            let mut num_sum = 0i64;
            let mut tbytes = 0u64;
            db.execute_prepared_stream_refs(&stmt, &[], |r| {
                rows += 1;
                if let ValueRef::Int64(v) = r[0] {
                    num_sum = num_sum.wrapping_add(v);
                }
                if let ValueRef::Int64(v) = r[1] {
                    num_sum = num_sum.wrapping_add(v);
                }
                if let ValueRef::Int64(v) = r[2] {
                    num_sum = num_sum.wrapping_add(v);
                }
                if let ValueRef::Text(s) = r[3] {
                    tbytes += s.len() as u64;
                }
                if let ValueRef::Text(s) = r[4] {
                    tbytes += s.len() as u64;
                }
                true
            })
            .unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(rows, ROW_COUNT as u64);
            assert_eq!(num_sum, exp_num_sum);
            assert_eq!(tbytes, exp_text_bytes);
            print_metric(mode, elapsed_ms, rows, total_disk_bytes(db_path));
            drop(db);
        }

        "sq_sql_select_all_64m" | "sq_sql_select_all_16m" => {
            let cache_kib = if mode.ends_with("16m") { 16384 } else { 65536 };
            let api = sqlite_ffi::SqliteApi::load_default().expect("sqlite3 library not found");
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), cache_kib);
                let stmt =
                    api.prepare(db, "SELECT id, user_id, score, status, payload FROM items;");
                let t0 = Instant::now();
                let mut rows = 0u64;
                let mut num_sum = 0i64;
                let mut tbytes = 0u64;
                loop {
                    let rc = (api.step)(stmt);
                    if rc == sqlite_ffi::SQLITE_ROW {
                        rows += 1;
                        num_sum = num_sum
                            .wrapping_add((api.column_int64)(stmt, 0))
                            .wrapping_add((api.column_int64)(stmt, 1))
                            .wrapping_add((api.column_int64)(stmt, 2));
                        let p3 = (api.column_text)(stmt, 3);
                        let n3 = (api.column_bytes)(stmt, 3) as u64;
                        if !p3.is_null() {
                            tbytes += n3;
                        }
                        let p4 = (api.column_text)(stmt, 4);
                        let n4 = (api.column_bytes)(stmt, 4) as u64;
                        if !p4.is_null() {
                            tbytes += n4;
                        }
                    } else if rc == sqlite_ffi::SQLITE_DONE {
                        break;
                    } else {
                        panic!("sqlite3_step rc={}", rc);
                    }
                }
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(rows, ROW_COUNT as u64);
                assert_eq!(num_sum, exp_num_sum);
                assert_eq!(tbytes, exp_text_bytes);
                print_metric(mode, elapsed_ms, rows, total_disk_bytes(db_path));
                (api.finalize)(stmt);
                (api.close)(db);
            }
        }

        "dt_sql_agg_64m" => {
            let opts = DatabaseOptions {
                buffer_pool_pages: 4096,
                sync_mode: SyncMode::Normal,
                wal_checkpoint_threshold_bytes: 0,
                ..DatabaseOptions::default()
            };
            let db = Database::open(db_path, opts).unwrap();
            let t0 = Instant::now();
            let res = db
                .execute_sql("SELECT COUNT(*), SUM(score) FROM items WHERE score >= 0")
                .unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(
                res.rows[0],
                vec![Value::Int64(ROW_COUNT), Value::Int64(exp_score_sum)]
            );
            print_metric(mode, elapsed_ms, ROW_COUNT as u64, total_disk_bytes(db_path));
            drop(db);
        }

        "sq_sql_agg_64m" => {
            let api = sqlite_ffi::SqliteApi::load_default().expect("sqlite3 library not found");
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), 65536);
                let stmt = api.prepare(
                    db,
                    "SELECT COUNT(*), SUM(score) FROM items WHERE score >= 0;",
                );
                let t0 = Instant::now();
                assert_eq!((api.step)(stmt), sqlite_ffi::SQLITE_ROW);
                let cnt = (api.column_int64)(stmt, 0);
                let sum = (api.column_int64)(stmt, 1);
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(cnt, ROW_COUNT);
                assert_eq!(sum, exp_score_sum);
                print_metric(mode, elapsed_ms, ROW_COUNT as u64, total_disk_bytes(db_path));
                (api.finalize)(stmt);
                (api.close)(db);
            }
        }

        "dt_sql_groupby_64m" => {
            let opts = DatabaseOptions {
                buffer_pool_pages: 4096,
                sync_mode: SyncMode::Normal,
                wal_checkpoint_threshold_bytes: 0,
                ..DatabaseOptions::default()
            };
            let db = Database::open(db_path, opts).unwrap();
            let t0 = Instant::now();
            let res = db
                .execute_sql(
                    "SELECT status, COUNT(*), SUM(score) FROM items GROUP BY status ORDER BY status",
                )
                .unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(res.rows.len(), 2);
            let total_cnt = match (&res.rows[0][1], &res.rows[1][1]) {
                (Value::Int64(a), Value::Int64(b)) => *a + *b,
                _ => panic!("bad count"),
            };
            let total_sum = match (&res.rows[0][2], &res.rows[1][2]) {
                (Value::Int64(a), Value::Int64(b)) => *a + *b,
                _ => panic!("bad sum"),
            };
            assert_eq!(total_cnt, ROW_COUNT);
            assert_eq!(total_sum, exp_score_sum);
            print_metric(mode, elapsed_ms, ROW_COUNT as u64, total_disk_bytes(db_path));
            drop(db);
        }

        "sq_sql_groupby_64m" => {
            let api = sqlite_ffi::SqliteApi::load_default().expect("sqlite3 library not found");
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), 65536);
                let stmt = api.prepare(
                    db,
                    "SELECT status, COUNT(*), SUM(score) FROM items GROUP BY status ORDER BY status;",
                );
                let t0 = Instant::now();
                let mut total_cnt = 0i64;
                let mut total_sum = 0i64;
                let mut groups = 0usize;
                while (api.step)(stmt) == sqlite_ffi::SQLITE_ROW {
                    let _st = (api.column_text)(stmt, 0);
                    total_cnt += (api.column_int64)(stmt, 1);
                    total_sum += (api.column_int64)(stmt, 2);
                    groups += 1;
                }
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(groups, 2);
                assert_eq!(total_cnt, ROW_COUNT);
                assert_eq!(total_sum, exp_score_sum);
                print_metric(mode, elapsed_ms, ROW_COUNT as u64, total_disk_bytes(db_path));
                (api.finalize)(stmt);
                (api.close)(db);
            }
        }

        "dt_sql_limit10_64m" => {
            let opts = DatabaseOptions {
                buffer_pool_pages: 4096,
                sync_mode: SyncMode::Normal,
                wal_checkpoint_threshold_bytes: 0,
                ..DatabaseOptions::default()
            };
            let db = Database::open(db_path, opts).unwrap();
            let t0 = Instant::now();
            let res = db
                .execute_sql("SELECT id, user_id, score, status, payload FROM items LIMIT 10")
                .unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(res.rows.len(), 10);
            print_metric(mode, elapsed_ms, 10, total_disk_bytes(db_path));
            drop(db);
        }

        "sq_sql_limit10_64m" => {
            let api = sqlite_ffi::SqliteApi::load_default().expect("sqlite3 library not found");
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), 65536);
                let stmt = api.prepare(
                    db,
                    "SELECT id, user_id, score, status, payload FROM items LIMIT 10;",
                );
                let t0 = Instant::now();
                let mut rows = 0u64;
                while (api.step)(stmt) == sqlite_ffi::SQLITE_ROW {
                    let _ = (api.column_int64)(stmt, 0);
                    let _ = (api.column_text)(stmt, 4);
                    rows += 1;
                }
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(rows, 10);
                print_metric(mode, elapsed_ms, rows, total_disk_bytes(db_path));
                (api.finalize)(stmt);
                (api.close)(db);
            }
        }

        other => panic!("unknown mode: {}", other),
    }
}

struct Metric {
    elapsed_ms: f64,
    disk_bytes: u64,
    live_rss: usize,
    peak_rss: usize,
}

fn spawn_worker(exe: &Path, mode: &str, db_path: &Path) -> Metric {
    let out = Command::new(exe)
        .arg("--worker")
        .arg(mode)
        .arg(db_path)
        .output()
        .expect("failed to spawn worker");
    if !out.status.success() {
        panic!(
            "worker {} failed:\nstdout: {}\nstderr: {}",
            mode,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .find(|l| l.starts_with("METRIC|"))
        .unwrap_or_else(|| panic!("no METRIC line for {}: {}", mode, stdout));
    let p: Vec<&str> = line.split('|').collect();
    Metric {
        elapsed_ms: p[2].parse().unwrap(),
        disk_bytes: p[4].parse().unwrap(),
        live_rss: p[5].parse().unwrap(),
        peak_rss: p[6].parse().unwrap(),
    }
}

fn mib(b: usize) -> f64 {
    b as f64 / (1024.0 * 1024.0)
}

fn mib_u64(b: u64) -> f64 {
    b as f64 / (1024.0 * 1024.0)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("--worker") {
        run_worker(&args[2], Path::new(&args[3]));
        return;
    }

    let exe = std::env::current_exe().unwrap();
    let base_dir = std::env::temp_dir().join("dovetail_bench_1m_fair");
    let _ = std::fs::create_dir_all(&base_dir);
    let dt_path = base_dir.join("items_1m.dtdb");
    let sq_path = base_dir.join("items_1m.sqlite");

    let sq_ver = sqlite_ffi::SqliteApi::load_default()
        .map(|a| a.version())
        .unwrap_or_else(|| "not found".into());

    println!("=================================================================================================");
    println!("  FAIR SQL-vs-SQL 1,000,000-Row Benchmark: DovetailDB vs SQLite {}", sq_ver);
    println!("  Same SQL, same 4096/txn, same 64M/16M cache, same WAL+NORMAL, isolated OS process per run");
    println!("=================================================================================================\n");

    let ins_dt = spawn_worker(&exe, "dt_sql_insert_1m_64m", &dt_path);
    let ins_sq = spawn_worker(&exe, "sq_sql_insert_1m_64m", &sq_path);

    let pairs: Vec<(&str, &str, &str)> = vec![
        ("SQL SELECT * (5 cols, 64 MiB)", "dt_sql_select_all_64m", "sq_sql_select_all_64m"),
        ("SQL SELECT * (5 cols, 16 MiB)", "dt_sql_select_all_16m", "sq_sql_select_all_16m"),
        ("SQL COUNT+SUM WHERE score>=0", "dt_sql_agg_64m", "sq_sql_agg_64m"),
        ("SQL GROUP BY status ORDER BY", "dt_sql_groupby_64m", "sq_sql_groupby_64m"),
        ("SQL SELECT * LIMIT 10", "dt_sql_limit10_64m", "sq_sql_limit10_64m"),
    ];

    println!(
        "{:<32} | {:>10} {:>10} | {:>10} {:>10} | {:>8}",
        "Benchmark (SQL vs SQL)", "DT Time", "SQ Time", "DT Peak", "SQ Peak", "Speedup"
    );
    println!("{}", "-".repeat(97));

    println!(
        "{:<32} | {:>8.1}ms {:>8.1}ms | {:>8.2} M {:>8.2} M | {:>7.2}x  (Disk: {:.1} vs {:.1} MiB)",
        "SQL INSERT 1M (4096/txn)+ckpt",
        ins_dt.elapsed_ms,
        ins_sq.elapsed_ms,
        mib(ins_dt.peak_rss),
        mib(ins_sq.peak_rss),
        ins_sq.elapsed_ms / ins_dt.elapsed_ms,
        mib_u64(ins_dt.disk_bytes),
        mib_u64(ins_sq.disk_bytes),
    );

    for (title, dt_mode, sq_mode) in pairs {
        let dt = spawn_worker(&exe, dt_mode, &dt_path);
        let sq = spawn_worker(&exe, sq_mode, &sq_path);
        let ratio = if dt.elapsed_ms > 0.01 {
            sq.elapsed_ms / dt.elapsed_ms
        } else {
            1.0
        };
        println!(
            "{:<32} | {:>8.1}ms {:>8.1}ms | {:>8.2} M {:>8.2} M | {:>7.2}x  (Live: {:.1} vs {:.1} M)",
            title,
            dt.elapsed_ms,
            sq.elapsed_ms,
            mib(dt.peak_rss),
            mib(sq.peak_rss),
            ratio,
            mib(dt.live_rss),
            mib(sq.live_rss),
        );
    }

    cleanup_db(&dt_path);
    cleanup_db(&sq_path);
}
