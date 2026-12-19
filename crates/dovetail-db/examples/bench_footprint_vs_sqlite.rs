#![cfg_attr(not(windows), allow(unused_imports, dead_code))]
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::process::Command;

use dovetail_common::{ColumnDef, DataType, Value};
use dovetail_db::{Database, DatabaseOptions};
use dovetail_wal::SyncMode;

#[cfg(windows)]
mod win_mem {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Default)]
    pub struct ProcessMemoryCountersEx {
        pub cb: u32,
        pub page_fault_count: u32,
        pub peak_working_set_size: usize,
        pub working_set_size: usize,
        pub quota_peak_paged_pool_usage: usize,
        pub quota_paged_pool_usage: usize,
        pub quota_peak_non_paged_pool_usage: usize,
        pub quota_non_paged_pool_usage: usize,
        pub pagefile_usage: usize,
        pub peak_pagefile_usage: usize,
        pub private_usage: usize,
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

    /// Returns `(current_rss_bytes, peak_rss_bytes, private_bytes)` for the current process.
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

#[cfg(windows)]
mod sqlite_ffi {
    use super::*;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lpLibFileName: *const c_char) -> *mut c_void;
        fn GetProcAddress(hModule: *mut c_void, lpProcName: *const c_char) -> *const c_void;
    }

    pub type Sqlite3 = c_void;
    pub type Sqlite3Stmt = c_void;
    pub const SQLITE_OK: c_int = 0;
    pub const SQLITE_DONE: c_int = 101;
    pub const SQLITE_TRANSIENT: isize = -1;

    pub struct SqliteApi {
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
        pub errmsg: unsafe extern "C" fn(*mut Sqlite3) -> *const c_char,
    }

    impl SqliteApi {
        pub fn load(dll_path: &str) -> Option<Self> {
            unsafe {
                let cpath = CString::new(dll_path).ok()?;
                let h = LoadLibraryA(cpath.as_ptr());
                if h.is_null() {
                    return None;
                }
                macro_rules! sym {
                    ($name:literal) => {{
                        let cname = CString::new($name).ok()?;
                        let p = GetProcAddress(h, cname.as_ptr());
                        if p.is_null() {
                            return None;
                        }
                        std::mem::transmute(p)
                    }};
                }
                let init: unsafe extern "C" fn() -> c_int = sym!("sqlite3_initialize");
                assert_eq!(init(), SQLITE_OK, "sqlite3_initialize failed");
                Some(Self {
                    open: sym!("sqlite3_open"),
                    close: sym!("sqlite3_close"),
                    exec: sym!("sqlite3_exec"),
                    prepare_v2: sym!("sqlite3_prepare_v2"),
                    bind_int64: sym!("sqlite3_bind_int64"),
                    bind_text: sym!("sqlite3_bind_text"),
                    step: sym!("sqlite3_step"),
                    reset: sym!("sqlite3_reset"),
                    finalize: sym!("sqlite3_finalize"),
                    errmsg: sym!("sqlite3_errmsg"),
                })
            }
        }

        pub unsafe fn exec_sql(&self, db: *mut Sqlite3, sql: &str) {
            let csql = CString::new(sql).unwrap();
            let mut errmsg: *mut c_char = std::ptr::null_mut();
            let rc = (self.exec)(db, csql.as_ptr(), std::ptr::null(), std::ptr::null_mut(), &mut errmsg);
            if rc != SQLITE_OK {
                let msg = if !errmsg.is_null() {
                    CStr::from_ptr(errmsg).to_string_lossy().into_owned()
                } else {
                    CStr::from_ptr((self.errmsg)(db)).to_string_lossy().into_owned()
                };
                panic!("sqlite3_exec failed ({}): {} | SQL: {}", rc, msg, sql);
            }
        }

        pub unsafe fn open_wal(&self, path: &str) -> *mut Sqlite3 {
            let cpath = CString::new(path).unwrap();
            let mut db: *mut Sqlite3 = std::ptr::null_mut();
            assert_eq!((self.open)(cpath.as_ptr(), &mut db), SQLITE_OK);
            self.exec_sql(db, "PRAGMA journal_mode=WAL;");
            self.exec_sql(db, "PRAGMA synchronous=NORMAL;");
            self.exec_sql(db, "PRAGMA cache_size=-65536;"); // 64 MiB cap
            self.exec_sql(db, "PRAGMA temp_store=MEMORY;");
            db
        }

        pub unsafe fn prepare(&self, db: *mut Sqlite3, sql: &str) -> *mut Sqlite3Stmt {
            let csql = CString::new(sql).unwrap();
            let mut stmt: *mut Sqlite3Stmt = std::ptr::null_mut();
            let rc = (self.prepare_v2)(db, csql.as_ptr(), -1, &mut stmt, std::ptr::null_mut());
            if rc != SQLITE_OK {
                let msg = CStr::from_ptr((self.errmsg)(db)).to_string_lossy().into_owned();
                panic!("sqlite3_prepare_v2 failed ({}): {} | SQL: {}", rc, msg, sql);
            }
            stmt
        }
    }
}

fn file_size_or_zero(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn cleanup_all(base: &Path) {
    let s = base.to_string_lossy().to_string();
    for suffix in ["", ".dtwal", ".dtdwb", ".lock", "-wal", "-shm", ".vac"] {
        let _ = std::fs::remove_file(format!("{}{}", s, suffix));
    }
}

fn measure_disk_dovetail(base: &Path) -> (u64, u64) {
    let main = file_size_or_zero(base);
    let wal = file_size_or_zero(Path::new(&format!("{}.dtwal", base.display())));
    (main, wal)
}

fn measure_disk_sqlite(base: &Path) -> (u64, u64) {
    let main = file_size_or_zero(base);
    let wal = file_size_or_zero(Path::new(&format!("{}-wal", base.display())))
        + file_size_or_zero(Path::new(&format!("{}-shm", base.display())));
    (main, wal)
}

fn make_json_doc(i: i64) -> String {
    let cities = ["Istanbul", "Ankara", "Izmir", "Trabzon", "Bursa", "Antalya", "Adana", "Konya", "Samsun", "Eskisehir"];
    let city = cities[(i as usize) % cities.len()];
    let tier = if i % 5 == 0 { "vip" } else { "std" };
    format!(
        r#"{{"user_id":{},"profile":{{"name":"user_{}","tier":"{}","active":true}},"address":{{"city":"{}","zip":34000,"country":"TR"}},"tags":["rust","db","perf"],"score":{}}}"#,
        i,
        i,
        tier,
        city,
        (i * 37) % 10000
    )
}

fn make_fts_doc(i: i64) -> String {
    let topics = [
        "embedded rust database engine with wal group commit and mvcc snapshot isolation",
        "dovetaildb istanbul benchmark comparing btree hinted slotted pages and overflow compression",
        "postgresql wire protocol adapter supporting dbeaver datagrip and extended query protocol",
        "full text search inverted index with okapi bm25 scoring and turkish unicode folding",
        "chacha20 poly1305 authenticated encryption at rest with doublewrite buffer crash recovery",
    ];
    format!("doc_{} {} extra_payload_token_{}", i, topics[(i as usize) % topics.len()], i % 500)
}

fn make_large_doc(i: i64) -> String {
    let chunk = format!(
        r#"{{"idx":{},"service":"telemetry-ingestor","region":"eu-central-1","status":"healthy","latency_ms":1.42,"message":"periodic_heartbeat_ok_with_structured_metadata"}},"#,
        i
    );
    let mut s = String::with_capacity(16_500);
    s.push('[');
    for _ in 0..100 {
        s.push_str(&chunk);
    }
    s.push_str(r#"{"end":true}]"#);
    s
}

fn make_medium_doc(i: i64) -> String {
    let chunk = format!(
        r#"{{"event_id":{},"service":"checkout-api","region":"eu-central-1","status":"ok","ms":2.4}},"#,
        i
    );
    let mut s = String::with_capacity(2200);
    s.push('[');
    for _ in 0..22 {
        s.push_str(&chunk);
    }
    s.push_str(r#"{"end":true}]"#);
    s
}

#[cfg(windows)]
fn run_dovetail_worker(scenario: &str, db_path: &Path) {
    cleanup_all(db_path);
    const CHUNK: usize = 4096;
    let opts = DatabaseOptions {
        buffer_pool_pages: 4096, // 64 MiB default
        sync_mode: SyncMode::Normal,
        wal_checkpoint_threshold_bytes: 0, // explicit checkpoint control
        ..DatabaseOptions::default()
    };
    let db = Database::open(db_path, opts).unwrap();

    match scenario {
        "s1_tiny" => {
            let tid = db
                .create_table(
                    "items",
                    vec![
                        ColumnDef::new("id", DataType::Int64, false),
                        ColumnDef::new("name", DataType::Text, false),
                    ],
                    0,
                )
                .unwrap();
            let batch: Vec<(i64, Vec<Value>)> = (0..100i64)
                .map(|i| (i, vec![Value::Int64(i), Value::Text(format!("item_{}", i))]))
                .collect();
            db.insert_batch_i64(tid, &batch).unwrap();
        }
        "s2_oltp100k" => {
            let tid = db
                .create_table(
                    "bench",
                    vec![
                        ColumnDef::new("id", DataType::Int64, false),
                        ColumnDef::new("score", DataType::Int64, false),
                        ColumnDef::new("amount", DataType::Int64, false),
                        ColumnDef::new("status", DataType::Text, false),
                        ColumnDef::new("bio", DataType::Text, false),
                    ],
                    0,
                )
                .unwrap();
            let mut chunk = Vec::with_capacity(CHUNK);
            for i in 0..100_000i64 {
                chunk.push((
                    i,
                    vec![
                        Value::Int64(i),
                        Value::Int64((i * 73) % 10000),
                        Value::Int64((i * 19) % 1000),
                        Value::Text(if i % 2 == 0 { "ACTIVE" } else { "PAUSED" }.into()),
                        Value::Text(format!("Short user profile bio entry number {}", i)),
                    ],
                ));
                if chunk.len() >= CHUNK {
                    db.insert_batch_i64(tid, &chunk).unwrap();
                    chunk.clear();
                }
            }
            if !chunk.is_empty() {
                db.insert_batch_i64(tid, &chunk).unwrap();
            }
            db.create_scalar_index(tid, "idx_score", 1).unwrap();
        }
        "s3a_json50k" | "s3b_json50k_gin" => {
            let tid = db
                .create_table(
                    "docs",
                    vec![
                        ColumnDef::new("id", DataType::Int64, false),
                        ColumnDef::new("doc", DataType::Jsonb, false),
                    ],
                    0,
                )
                .unwrap();
            let mut chunk = Vec::with_capacity(CHUNK);
            for i in 0..50_000i64 {
                let djb = db.parse_json(&make_json_doc(i)).unwrap();
                chunk.push((i, vec![Value::Int64(i), djb]));
                if chunk.len() >= CHUNK {
                    db.insert_batch_i64(tid, &chunk).unwrap();
                    chunk.clear();
                }
            }
            if !chunk.is_empty() {
                db.insert_batch_i64(tid, &chunk).unwrap();
            }
            if scenario == "s3b_json50k_gin" {
                db.create_json_gin_index(tid, "idx_doc_gin", 1).unwrap();
            }
        }
        "s4_fts50k" => {
            let tid = db
                .create_table(
                    "articles",
                    vec![
                        ColumnDef::new("id", DataType::Int64, false),
                        ColumnDef::new("body", DataType::Text, false),
                    ],
                    0,
                )
                .unwrap();
            let mut chunk = Vec::with_capacity(CHUNK);
            for i in 0..50_000i64 {
                chunk.push((i, vec![Value::Int64(i), Value::Text(make_fts_doc(i))]));
                if chunk.len() >= CHUNK {
                    db.insert_batch_i64(tid, &chunk).unwrap();
                    chunk.clear();
                }
            }
            if !chunk.is_empty() {
                db.insert_batch_i64(tid, &chunk).unwrap();
            }
            db.create_fts_index(tid, "idx_body_fts", 1).unwrap();
        }
        "s5_medium5k" => {
            let tid = db
                .create_table(
                    "events",
                    vec![
                        ColumnDef::new("id", DataType::Int64, false),
                        ColumnDef::new("payload", DataType::Text, false),
                    ],
                    0,
                )
                .unwrap();
            let mut chunk = Vec::with_capacity(512);
            for i in 0..5_000i64 {
                chunk.push((i, vec![Value::Int64(i), Value::Text(make_medium_doc(i))]));
                if chunk.len() >= 512 {
                    db.insert_batch_i64(tid, &chunk).unwrap();
                    chunk.clear();
                }
            }
            if !chunk.is_empty() {
                db.insert_batch_i64(tid, &chunk).unwrap();
            }
        }
        "s6_large1k" => {
            let tid = db
                .create_table(
                    "blobs",
                    vec![
                        ColumnDef::new("id", DataType::Int64, false),
                        ColumnDef::new("payload", DataType::Text, false),
                    ],
                    0,
                )
                .unwrap();
            let mut chunk = Vec::with_capacity(128);
            for i in 0..1_000i64 {
                chunk.push((i, vec![Value::Int64(i), Value::Text(make_large_doc(i))]));
                if chunk.len() >= 128 {
                    db.insert_batch_i64(tid, &chunk).unwrap();
                    chunk.clear();
                }
            }
            if !chunk.is_empty() {
                db.insert_batch_i64(tid, &chunk).unwrap();
            }
        }
        other => panic!("Unknown scenario: {}", other),
    }

    let (pre_main, pre_wal) = measure_disk_dovetail(db_path);
    db.checkpoint().unwrap();
    let (post_main, post_wal) = measure_disk_dovetail(db_path);

    let vac_path = PathBuf::from(format!("{}.vac", db_path.display()));
    let _ = std::fs::remove_file(&vac_path);
    db.vacuum_into(&vac_path).unwrap();
    let vac_size = file_size_or_zero(&vac_path);
    let _ = std::fs::remove_file(&vac_path);

    let (cur_rss, peak_rss, priv_bytes) = win_mem::current_process_memory();
    drop(db);
    println!(
        "METRICS pre_main={} pre_wal={} post_main={} post_wal={} vac={} cur_rss={} peak_rss={} priv={}",
        pre_main, pre_wal, post_main, post_wal, vac_size, cur_rss, peak_rss, priv_bytes
    );
}

#[cfg(windows)]
fn run_sqlite_worker(scenario: &str, db_path: &Path) {
    cleanup_all(db_path);
    let dll = r"C:\Users\Serkan\AppData\Local\Programs\Python\Python312\DLLs\sqlite3.dll";
    let sq = sqlite_ffi::SqliteApi::load(dll).expect("Could not load sqlite3.dll");
    let path_str = db_path.to_string_lossy().to_string();

    unsafe {
        let conn = sq.open_wal(&path_str);
        match scenario {
            "s1_tiny" => {
                sq.exec_sql(conn, "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);");
                let stmt = sq.prepare(conn, "INSERT INTO items VALUES (?1, ?2);");
                sq.exec_sql(conn, "BEGIN;");
                for i in 0..100i64 {
                    let s = format!("item_{}", i);
                    (sq.bind_int64)(stmt, 1, i);
                    (sq.bind_text)(stmt, 2, s.as_ptr() as *const c_char, s.len() as c_int, sqlite_ffi::SQLITE_TRANSIENT);
                    assert_eq!((sq.step)(stmt), sqlite_ffi::SQLITE_DONE);
                    (sq.reset)(stmt);
                }
                sq.exec_sql(conn, "COMMIT;");
                (sq.finalize)(stmt);
            }
            "s2_oltp100k" => {
                sq.exec_sql(conn, "CREATE TABLE bench (id INTEGER PRIMARY KEY, score INTEGER, amount INTEGER, status TEXT, bio TEXT);");
                let stmt = sq.prepare(conn, "INSERT INTO bench VALUES (?1, ?2, ?3, ?4, ?5);");
                sq.exec_sql(conn, "BEGIN;");
                for i in 0..100_000i64 {
                    let status = if i % 2 == 0 { "ACTIVE" } else { "PAUSED" };
                    let bio = format!("Short user profile bio entry number {}", i);
                    (sq.bind_int64)(stmt, 1, i);
                    (sq.bind_int64)(stmt, 2, (i * 73) % 10000);
                    (sq.bind_int64)(stmt, 3, (i * 19) % 1000);
                    (sq.bind_text)(stmt, 4, status.as_ptr() as *const c_char, status.len() as c_int, sqlite_ffi::SQLITE_TRANSIENT);
                    (sq.bind_text)(stmt, 5, bio.as_ptr() as *const c_char, bio.len() as c_int, sqlite_ffi::SQLITE_TRANSIENT);
                    assert_eq!((sq.step)(stmt), sqlite_ffi::SQLITE_DONE);
                    (sq.reset)(stmt);
                }
                sq.exec_sql(conn, "COMMIT;");
                (sq.finalize)(stmt);
                sq.exec_sql(conn, "CREATE INDEX idx_score ON bench (score);");
            }
            "s3a_json50k" | "s3b_json50k_gin" => {
                sq.exec_sql(conn, "CREATE TABLE docs (id INTEGER PRIMARY KEY, doc BLOB NOT NULL);");
                let stmt = sq.prepare(conn, "INSERT INTO docs VALUES (?1, jsonb(?2));");
                sq.exec_sql(conn, "BEGIN;");
                for i in 0..50_000i64 {
                    let j = make_json_doc(i);
                    (sq.bind_int64)(stmt, 1, i);
                    (sq.bind_text)(stmt, 2, j.as_ptr() as *const c_char, j.len() as c_int, sqlite_ffi::SQLITE_TRANSIENT);
                    assert_eq!((sq.step)(stmt), sqlite_ffi::SQLITE_DONE);
                    (sq.reset)(stmt);
                }
                sq.exec_sql(conn, "COMMIT;");
                (sq.finalize)(stmt);
            }
            "s4_fts50k" => {
                sq.exec_sql(conn, "CREATE TABLE articles (id INTEGER PRIMARY KEY, body TEXT NOT NULL);");
                sq.exec_sql(conn, "CREATE VIRTUAL TABLE articles_fts USING fts5(body, content='articles', content_rowid='id');");
                let stmt = sq.prepare(conn, "INSERT INTO articles VALUES (?1, ?2);");
                sq.exec_sql(conn, "BEGIN;");
                for i in 0..50_000i64 {
                    let body = make_fts_doc(i);
                    (sq.bind_int64)(stmt, 1, i);
                    (sq.bind_text)(stmt, 2, body.as_ptr() as *const c_char, body.len() as c_int, sqlite_ffi::SQLITE_TRANSIENT);
                    assert_eq!((sq.step)(stmt), sqlite_ffi::SQLITE_DONE);
                    (sq.reset)(stmt);
                }
                sq.exec_sql(conn, "COMMIT;");
                (sq.finalize)(stmt);
                sq.exec_sql(conn, "INSERT INTO articles_fts(articles_fts) VALUES('rebuild');");
            }
            "s5_medium5k" => {
                sq.exec_sql(conn, "CREATE TABLE events (id INTEGER PRIMARY KEY, payload TEXT NOT NULL);");
                let stmt = sq.prepare(conn, "INSERT INTO events VALUES (?1, ?2);");
                sq.exec_sql(conn, "BEGIN;");
                for i in 0..5_000i64 {
                    let body = make_medium_doc(i);
                    (sq.bind_int64)(stmt, 1, i);
                    (sq.bind_text)(stmt, 2, body.as_ptr() as *const c_char, body.len() as c_int, sqlite_ffi::SQLITE_TRANSIENT);
                    assert_eq!((sq.step)(stmt), sqlite_ffi::SQLITE_DONE);
                    (sq.reset)(stmt);
                }
                sq.exec_sql(conn, "COMMIT;");
                (sq.finalize)(stmt);
            }
            "s6_large1k" => {
                sq.exec_sql(conn, "CREATE TABLE blobs (id INTEGER PRIMARY KEY, payload TEXT NOT NULL);");
                let stmt = sq.prepare(conn, "INSERT INTO blobs VALUES (?1, ?2);");
                sq.exec_sql(conn, "BEGIN;");
                for i in 0..1_000i64 {
                    let body = make_large_doc(i);
                    (sq.bind_int64)(stmt, 1, i);
                    (sq.bind_text)(stmt, 2, body.as_ptr() as *const c_char, body.len() as c_int, sqlite_ffi::SQLITE_TRANSIENT);
                    assert_eq!((sq.step)(stmt), sqlite_ffi::SQLITE_DONE);
                    (sq.reset)(stmt);
                }
                sq.exec_sql(conn, "COMMIT;");
                (sq.finalize)(stmt);
            }
            other => panic!("Unknown scenario: {}", other),
        }

        let (pre_main, pre_wal) = measure_disk_sqlite(db_path);
        sq.exec_sql(conn, "PRAGMA wal_checkpoint(TRUNCATE);");
        let (post_main, post_wal) = measure_disk_sqlite(db_path);

        let vac_path = PathBuf::from(format!("{}.vac", db_path.display()));
        let _ = std::fs::remove_file(&vac_path);
        sq.exec_sql(conn, &format!("VACUUM INTO '{}';", vac_path.to_string_lossy().replace('\'', "''")));
        let vac_size = file_size_or_zero(&vac_path);
        let _ = std::fs::remove_file(&vac_path);

        let (cur_rss, peak_rss, priv_bytes) = win_mem::current_process_memory();
        (sq.close)(conn);
        println!(
            "METRICS pre_main={} pre_wal={} post_main={} post_wal={} vac={} cur_rss={} peak_rss={} priv={}",
            pre_main, pre_wal, post_main, post_wal, vac_size, cur_rss, peak_rss, priv_bytes
        );
    }
}

#[derive(Debug, Default)]
struct Metrics {
    pre_main: u64,
    pre_wal: u64,
    post_main: u64,
    post_wal: u64,
    vac: u64,
    cur_rss: u64,
    peak_rss: u64,
    priv_bytes: u64,
}

fn parse_metrics(stdout: &str) -> Metrics {
    let mut m = Metrics::default();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("METRICS ") {
            for tok in rest.split_whitespace() {
                if let Some((k, v)) = tok.split_once('=') {
                    let n: u64 = v.parse().unwrap_or(0);
                    match k {
                        "pre_main" => m.pre_main = n,
                        "pre_wal" => m.pre_wal = n,
                        "post_main" => m.post_main = n,
                        "post_wal" => m.post_wal = n,
                        "vac" => m.vac = n,
                        "cur_rss" => m.cur_rss = n,
                        "peak_rss" => m.peak_rss = n,
                        "priv" => m.priv_bytes = n,
                        _ => {}
                    }
                }
            }
        }
    }
    m
}

fn fmt_mb(bytes: u64) -> String {
    if bytes < 1024 * 1024 {
        format!("{:>7.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:>7.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(not(windows))]
fn main() {
    println!("bench_footprint_vs_sqlite runs on Windows (uses Win32 K32GetProcessMemoryInfo & sqlite3.dll).");
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 4 && args[1] == "--worker" {
        let engine = args[2].as_str();
        let scenario = args[3].as_str();
        let tmp = std::env::temp_dir().join(format!("dt_fp_{}_{}.dat", engine, scenario));
        match engine {
            "dovetail" => run_dovetail_worker(scenario, &tmp),
            "sqlite" => run_sqlite_worker(scenario, &tmp),
            _ => panic!("unknown engine"),
        }
        cleanup_all(&tmp);
        return;
    }

    let exe = std::env::current_exe().unwrap();
    let scenarios = [
        ("s1_tiny", "S1: Tiny DB (100 rows, 64 MiB cap)"),
        ("s2_oltp100k", "S2: OLTP 100K Rows + Scalar Index"),
        ("s3a_json50k", "S3a: 50K JSONB (Apples-to-Apples, No GIN)"),
        ("s3b_json50k_gin", "S3b: 50K JSONB (+GIN vs SQLite No-GIN)"),
        ("s4_fts50k", "S4: 50K Docs Full-Text (FTS vs SQLite FTS5)"),
        ("s5_medium5k", "S5: 5K Medium Docs (~2 KiB ea, ~10 MiB raw)"),
        ("s6_large1k", "S6: 1K Large Docs (~16 KiB ea, ~16 MiB raw)"),
    ];

    println!("========================================================================================================================");
    println!("  DovetailDB vs Native C SQLite 3.49.1 (WAL) — Isolated-Process Disk Footprint & RAM Usage Benchmark");
    println!("  Each engine runs in its own fresh OS child process | Release Build | 64 MiB Buffer/Cache Limit");
    println!("========================================================================================================================\n");

    println!("--- ON-DISK FILE SIZE (After Checkpoint & After VACUUM INTO Single-File Snapshot) ---");
    println!(
        "{:<46} | {:>13} | {:>13} | {:>13} | {:>13}",
        "Scenario", "DT .dtdb", "SQ .db", "DT VACUUM", "SQ VACUUM"
    );
    println!("{}", "-".repeat(110));

    let mut results = Vec::new();
    for (code, label) in &scenarios {
        let out_dt = Command::new(&exe)
            .args(["--worker", "dovetail", code])
            .output()
            .expect("spawn dovetail worker");
        assert!(
            out_dt.status.success(),
            "dovetail worker {} failed: {}",
            code,
            String::from_utf8_lossy(&out_dt.stderr)
        );
        let m_dt = parse_metrics(&String::from_utf8_lossy(&out_dt.stdout));

        let out_sq = Command::new(&exe)
            .args(["--worker", "sqlite", code])
            .output()
            .expect("spawn sqlite worker");
        assert!(
            out_sq.status.success(),
            "sqlite worker {} failed: {}",
            code,
            String::from_utf8_lossy(&out_sq.stderr)
        );
        let m_sq = parse_metrics(&String::from_utf8_lossy(&out_sq.stdout));

        println!(
            "{:<46} | {:>13} | {:>13} | {:>13} | {:>13}",
            label,
            fmt_mb(m_dt.post_main),
            fmt_mb(m_sq.post_main),
            fmt_mb(m_dt.vac),
            fmt_mb(m_sq.vac),
        );
        results.push((*label, m_dt, m_sq));
    }

    println!("\n--- ISOLATED PROCESS MEMORY USAGE (Peak Working Set RSS & Live Working Set) ---");
    println!(
        "{:<46} | {:>13} | {:>13} | {:>13} | {:>13}",
        "Scenario", "DT Peak RSS", "SQ Peak RSS", "DT Live RSS", "SQ Live RSS"
    );
    println!("{}", "-".repeat(110));
    for (label, m_dt, m_sq) in &results {
        println!(
            "{:<46} | {:>13} | {:>13} | {:>13} | {:>13}",
            label,
            fmt_mb(m_dt.peak_rss),
            fmt_mb(m_sq.peak_rss),
            fmt_mb(m_dt.cur_rss),
            fmt_mb(m_sq.cur_rss),
        );
    }

    println!("\n--- WAL SIZE BEFORE CHECKPOINT (Includes Pre-Allocated WAL) ---");
    println!(
        "{:<46} | {:>13} | {:>13}",
        "Scenario", "DT .dtwal", "SQ -wal+-shm"
    );
    println!("{}", "-".repeat(80));
    for (label, m_dt, m_sq) in &results {
        println!(
            "{:<46} | {:>13} | {:>13}",
            label,
            fmt_mb(m_dt.pre_wal),
            fmt_mb(m_sq.pre_wal),
        );
    }
    println!();
}
