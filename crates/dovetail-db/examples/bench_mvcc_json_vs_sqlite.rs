#![cfg_attr(not(windows), allow(unused_imports, dead_code))]
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use dovetail_common::{ColumnDef, DataType, Value};
use dovetail_db::{Database, DatabaseOptions};
use dovetail_wal::SyncMode;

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
    pub const SQLITE_ROW: c_int = 100;
    pub const SQLITE_DONE: c_int = 101;
    pub const SQLITE_STATIC: isize = 0;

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
        pub column_int64: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> i64,
        pub errmsg: unsafe extern "C" fn(*mut Sqlite3) -> *const c_char,
        pub libversion: unsafe extern "C" fn() -> *const c_char,
    }

    unsafe impl Send for SqliteApi {}
    unsafe impl Sync for SqliteApi {}

    impl SqliteApi {
        pub fn load(dll_path: &str) -> Option<Self> {
            let cpath = CString::new(dll_path).ok()?;
            unsafe {
                let h = LoadLibraryA(cpath.as_ptr());
                if h.is_null() {
                    return None;
                }
                macro_rules! sym {
                    ($name:literal) => {{
                        let cname = CString::new($name).unwrap();
                        let p = GetProcAddress(h, cname.as_ptr());
                        assert!(!p.is_null(), "Missing symbol {}", $name);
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
                    column_int64: sym!("sqlite3_column_int64"),
                    errmsg: sym!("sqlite3_errmsg"),
                    libversion: sym!("sqlite3_libversion"),
                })
            }
        }

        pub unsafe fn exec_sql(&self, db: *mut Sqlite3, sql: &str) {
            let csql = CString::new(sql).unwrap();
            let rc = (self.exec)(
                db,
                csql.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if rc != SQLITE_OK {
                let msg = CStr::from_ptr((self.errmsg)(db)).to_string_lossy();
                panic!("SQLite exec failed ({}): {} for SQL: {}", rc, msg, sql);
            }
        }
    }
}

fn cleanup(base: &PathBuf) {
    let _ = std::fs::remove_file(base);
    for suffix in [".dtwal", "-wal", "-shm"] {
        let mut s = base.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
}

fn main() {
    let n_docs: i64 = 50_000;

    let dt_path = std::env::temp_dir().join("bench_json_dt.dtdb");
    let sq_path = std::env::temp_dir().join("bench_json_sq.db");
    cleanup(&dt_path);
    cleanup(&sq_path);

    // Pre-generate 50,000 realistic nested e-commerce JSON documents
    let cities = [
        "Istanbul", "Ankara", "Izmir", "Bursa", "Antalya", "Adana", "Konya", "Trabzon", "Eskisehir",
        "Mersin",
    ];
    let countries = ["TR", "DE", "US", "UK"];
    let mut raw_jsons: Vec<String> = Vec::with_capacity(n_docs as usize);
    let mut raw_text_bytes = 0usize;
    for i in 0..n_docs {
        let city = cities[(i as usize) % cities.len()];
        let country = countries[(i as usize) % countries.len()];
        let vip = if i % 50 == 0 { r#","vip""# } else { "" };
        let json = format!(
            r#"{{"order_id":{},"customer":{{"tier":"gold","loyalty_pts":{}}},"shipping":{{"country":"{}","address":{{"city":"{}","zip":{}}}}},"tags":["online","mobile"{}],"total":{}}}"#,
            i,
            (i * 13) % 5000,
            country,
            city,
            34000 + (i % 900),
            vip,
            (i % 500) * 10 + 99
        );
        raw_text_bytes += json.len();
        raw_jsons.push(json);
    }

    println!("===================================================================================");
    println!("  DovetailDB (Faz 2 & 3: MVCC + DJB JSON + GIN) vs Native C SQLite 3.49.1 (JSONB)");
    println!("  Dataset: {} nested JSON documents | Buffer/Cache: 64 MiB | Release Build", n_docs);
    println!("===================================================================================\n");

    // ---------------- DovetailDB JSON Benchmarks ----------------
    let db = Database::open(
        &dt_path,
        DatabaseOptions {
            buffer_pool_pages: 4096,
            sync_mode: SyncMode::Normal,
            wal_prealloc_bytes: 32 * 1024 * 1024,
            ..DatabaseOptions::default()
        },
    )
    .unwrap();
    let tid = db
        .create_table(
            "orders",
            vec![
                ColumnDef::new("id", DataType::Int64, false),
                ColumnDef::new("doc", DataType::Jsonb, false),
            ],
            0,
        )
        .unwrap();

    // Parse & load into DJB
    let t0 = Instant::now();
    let mut djb_bytes_total = 0usize;
    let mut rows = Vec::with_capacity(n_docs as usize);
    for (i, j) in raw_jsons.iter().enumerate() {
        let v = db.parse_json(j).unwrap();
        if let Value::Jsonb(ref b) = v {
            djb_bytes_total += b.len();
        }
        rows.push((i as i64, vec![Value::Int64(i as i64), v]));
    }
    db.insert_batch_i64(tid, &rows).unwrap();
    let dt_load = t0.elapsed();

    // Bench J1: Unindexed nested JSON path scan (`doc->>'$.shipping.address.city' = 'Trabzon'`)
    let t0 = Instant::now();
    let dt_path_cnt = db
        .scan_json_path_eq_str(tid, 1, "$.shipping.address.city", "Trabzon")
        .unwrap();
    let dt_path_scan = t0.elapsed();

    // Bench J2: Unindexed deep `@>` containment scan (`city=Istanbul AND tags contains "vip"`)
    let probe = r#"{"shipping":{"address":{"city":"Istanbul"}},"tags":["vip"]}"#;
    let t0 = Instant::now();
    let dt_contains_scan_cnt = db.scan_json_contains(tid, 1, probe).unwrap();
    let dt_contains_scan = t0.elapsed();

    // Create Expression Index & GIN Index!
    db.create_json_path_index(tid, "idx_city", 1, "$.shipping.address.city")
        .unwrap();
    db.create_json_gin_index(tid, "idx_doc_gin", 1).unwrap();

    // Bench J3: Indexed JSON Path Expression lookup (100 repeated lookups for stable timing)
    let t0 = Instant::now();
    let mut dt_expr_cnt = 0usize;
    for _ in 0..100 {
        dt_expr_cnt = db
            .query_json_path_eq_str(tid, "idx_city", "Trabzon")
            .unwrap()
            .len();
    }
    let dt_expr_lookup = t0.elapsed() / 100;

    // Bench J4: GIN Inverted Path Index `@>` containment lookup (100 repeated lookups)
    let t0 = Instant::now();
    let mut dt_gin_cnt = 0usize;
    for _ in 0..100 {
        dt_gin_cnt = db
            .query_json_contains_gin(tid, "idx_doc_gin", probe)
            .unwrap()
            .len();
    }
    let dt_gin_lookup = t0.elapsed() / 100;

    assert_eq!(dt_path_cnt as usize, dt_expr_cnt);
    assert_eq!(dt_contains_scan_cnt as usize, dt_gin_cnt);

    // Bench M1: Mixed Concurrent MVCC (4 Snapshot Reader threads + 4 Durable Writer threads, FULL)
    let db_mvcc = Arc::new(db);
    let t0 = Instant::now();
    let mut handles = Vec::new();
    // 4 Reader threads running consistent MVCC snapshot transactions concurrently!
    for _ in 0..4 {
        let d = db_mvcc.clone();
        handles.push(std::thread::spawn(move || {
            let mut total_hits = 0u64;
            for iter in 0..20 {
                let tx = d.begin_txn();
                let pk = (iter * 137) as i64;
                if tx.get_row_i64(tid, pk).unwrap().is_some() {
                    total_hits += 1;
                }
                tx.commit().unwrap();
            }
            total_hits
        }));
    }
    // 4 Writer threads committing explicit ACID transactions concurrently!
    for w in 0..4 {
        let d = db_mvcc.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..50i64 {
                let pk = 100_000 + (w as i64) * 1000 + i;
                let mut tx = d.begin_txn();
                let j = d
                    .parse_json(r#"{"shipping":{"address":{"city":"Istanbul"}},"tags":["vip"]}"#)
                    .unwrap();
                tx.put_row_i64(tid, pk, &[Value::Int64(pk), j]).unwrap();
                tx.commit().unwrap();
            }
            50u64
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let dt_mvcc_mixed = t0.elapsed();
    drop(db_mvcc);

    // ---------------- Native C SQLite 3.49.1 (TEXT JSON + Native JSONB) ----------------
    #[cfg(windows)]
    {
        let dll = r"C:\Users\Serkan\AppData\Local\Programs\Python\Python312\DLLs\sqlite3.dll";
        if let Some(sq) = sqlite_ffi::SqliteApi::load(dll) {
            let ver = unsafe { CStr::from_ptr((sq.libversion)()).to_string_lossy().into_owned() };
            println!("Loaded native SQLite C library: v{}\n", ver);

            unsafe {
                let mut conn: *mut sqlite_ffi::Sqlite3 = std::ptr::null_mut();
                let cpath = CString::new(sq_path.to_str().unwrap()).unwrap();
                assert_eq!((sq.open)(cpath.as_ptr(), &mut conn), sqlite_ffi::SQLITE_OK);
                sq.exec_sql(conn, "PRAGMA journal_mode=WAL;");
                sq.exec_sql(conn, "PRAGMA synchronous=NORMAL;");
                sq.exec_sql(conn, "PRAGMA cache_size=-65536;");
                sq.exec_sql(
                    conn,
                    "CREATE TABLE orders_txt (id INTEGER PRIMARY KEY, doc TEXT NOT NULL);",
                );
                sq.exec_sql(
                    conn,
                    "CREATE TABLE orders_jsonb (id INTEGER PRIMARY KEY, doc BLOB NOT NULL);",
                );

                // Load TEXT JSON table
                let ins_txt = CString::new("INSERT INTO orders_txt VALUES (?1, ?2)").unwrap();
                let mut st: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!(
                    (sq.prepare_v2)(conn, ins_txt.as_ptr(), -1, &mut st, std::ptr::null_mut()),
                    sqlite_ffi::SQLITE_OK
                );
                sq.exec_sql(conn, "BEGIN IMMEDIATE;");
                for (i, j) in raw_jsons.iter().enumerate() {
                    (sq.bind_int64)(st, 1, i as i64);
                    (sq.bind_text)(st, 2, j.as_ptr() as *const c_char, j.len() as c_int, sqlite_ffi::SQLITE_STATIC);
                    assert_eq!((sq.step)(st), sqlite_ffi::SQLITE_DONE);
                    (sq.reset)(st);
                }
                sq.exec_sql(conn, "COMMIT;");
                (sq.finalize)(st);

                // Load SQLite Native JSONB table via jsonb(?2)
                let ins_b = CString::new("INSERT INTO orders_jsonb VALUES (?1, jsonb(?2))").unwrap();
                let mut stb: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!(
                    (sq.prepare_v2)(conn, ins_b.as_ptr(), -1, &mut stb, std::ptr::null_mut()),
                    sqlite_ffi::SQLITE_OK
                );
                let t0 = Instant::now();
                sq.exec_sql(conn, "BEGIN IMMEDIATE;");
                for (i, j) in raw_jsons.iter().enumerate() {
                    (sq.bind_int64)(stb, 1, i as i64);
                    (sq.bind_text)(stb, 2, j.as_ptr() as *const c_char, j.len() as c_int, sqlite_ffi::SQLITE_STATIC);
                    assert_eq!((sq.step)(stb), sqlite_ffi::SQLITE_DONE);
                    (sq.reset)(stb);
                }
                sq.exec_sql(conn, "COMMIT;");
                let sq_jsonb_load = t0.elapsed();
                (sq.finalize)(stb);

                // Measure SQLite JSONB stored payload size
                let mut sz_stmt: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                let sz_sql = CString::new("SELECT SUM(length(doc)) FROM orders_jsonb").unwrap();
                assert_eq!((sq.prepare_v2)(conn, sz_sql.as_ptr(), -1, &mut sz_stmt, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);
                assert_eq!((sq.step)(sz_stmt), sqlite_ffi::SQLITE_ROW);
                let sq_jsonb_bytes = (sq.column_int64)(sz_stmt, 0) as usize;
                (sq.finalize)(sz_stmt);

                // Bench J1a: SQLite TEXT JSON nested path scan
                let q_txt = CString::new("SELECT COUNT(*) FROM orders_txt WHERE json_extract(doc, '$.shipping.address.city') = 'Trabzon'").unwrap();
                let mut s1: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!((sq.prepare_v2)(conn, q_txt.as_ptr(), -1, &mut s1, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);
                let t0 = Instant::now();
                assert_eq!((sq.step)(s1), sqlite_ffi::SQLITE_ROW);
                let sq_txt_cnt = (sq.column_int64)(s1, 0) as u64;
                let sq_txt_scan = t0.elapsed();
                (sq.finalize)(s1);

                // Bench J1b: SQLite Native JSONB nested path scan
                let q_b = CString::new("SELECT COUNT(*) FROM orders_jsonb WHERE doc ->> '$.shipping.address.city' = 'Trabzon'").unwrap();
                let mut s2: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!((sq.prepare_v2)(conn, q_b.as_ptr(), -1, &mut s2, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);
                let t0 = Instant::now();
                assert_eq!((sq.step)(s2), sqlite_ffi::SQLITE_ROW);
                let sq_b_cnt = (sq.column_int64)(s2, 0) as u64;
                let sq_b_scan = t0.elapsed();
                (sq.finalize)(s2);
                assert_eq!(dt_path_cnt, sq_txt_cnt);
                assert_eq!(dt_path_cnt, sq_b_cnt);

                // Bench J2: SQLite JSONB equivalent of `@>` deep containment (city='Istanbul' AND 'vip' in $.tags)
                let q_cont = CString::new(
                    "SELECT COUNT(*) FROM orders_jsonb WHERE doc ->> '$.shipping.address.city' = 'Istanbul' AND EXISTS (SELECT 1 FROM json_each(doc, '$.tags') WHERE value = 'vip')"
                ).unwrap();
                let mut s3: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!((sq.prepare_v2)(conn, q_cont.as_ptr(), -1, &mut s3, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);
                let t0 = Instant::now();
                assert_eq!((sq.step)(s3), sqlite_ffi::SQLITE_ROW);
                let sq_cont_cnt = (sq.column_int64)(s3, 0) as u64;
                let sq_cont_scan = t0.elapsed();
                (sq.finalize)(s3);
                assert_eq!(dt_contains_scan_cnt, sq_cont_cnt);

                // Bench J3: SQLite Expression Index lookup on JSONB
                sq.exec_sql(
                    conn,
                    "CREATE INDEX idx_sq_city ON orders_jsonb (doc ->> '$.shipping.address.city');",
                );
                let q_idx = CString::new("SELECT id FROM orders_jsonb WHERE doc ->> '$.shipping.address.city' = 'Trabzon'").unwrap();
                let mut s4: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!((sq.prepare_v2)(conn, q_idx.as_ptr(), -1, &mut s4, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);
                let t0 = Instant::now();
                let mut sq_idx_cnt = 0usize;
                for _ in 0..100 {
                    sq_idx_cnt = 0;
                    while (sq.step)(s4) == sqlite_ffi::SQLITE_ROW {
                        sq_idx_cnt += 1;
                    }
                    (sq.reset)(s4);
                }
                let sq_expr_lookup = t0.elapsed() / 100;
                (sq.finalize)(s4);
                assert_eq!(dt_expr_cnt, sq_idx_cnt);

                (sq.close)(conn);

                let speedup = |sq_d: std::time::Duration, dt_d: std::time::Duration| -> f64 {
                    sq_d.as_secs_f64() / dt_d.as_secs_f64()
                };

                println!(
                    "{:<48} | {:>11} | {:>11} | {:>9}",
                    "JSON Benchmark (50K Nested Docs)", "DovetailDB", "SQLite 3.49", "Speedup"
                );
                println!("{}", "-".repeat(88));
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>7.2}x",
                    "1. Parse + Load 50K Binary JSON (DJB vs JSONB)",
                    dt_load.as_secs_f64() * 1e3,
                    sq_jsonb_load.as_secs_f64() * 1e3,
                    speedup(sq_jsonb_load, dt_load)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>7.2}x",
                    "2a. Unindexed Nested Path Scan (vs SQLite TEXT)",
                    dt_path_scan.as_secs_f64() * 1e3,
                    sq_txt_scan.as_secs_f64() * 1e3,
                    speedup(sq_txt_scan, dt_path_scan)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>7.2}x",
                    "2b. Unindexed Nested Path Scan (vs SQLite JSONB)",
                    dt_path_scan.as_secs_f64() * 1e3,
                    sq_b_scan.as_secs_f64() * 1e3,
                    speedup(sq_b_scan, dt_path_scan)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>7.2}x",
                    "3. Indexed Path Expression Lookup (city=Trabzon)",
                    dt_expr_lookup.as_secs_f64() * 1e3,
                    sq_expr_lookup.as_secs_f64() * 1e3,
                    speedup(sq_expr_lookup, dt_expr_lookup)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>7.2}x",
                    "4a. Deep @> Containment Scan (unindexed)",
                    dt_contains_scan.as_secs_f64() * 1e3,
                    sq_cont_scan.as_secs_f64() * 1e3,
                    speedup(sq_cont_scan, dt_contains_scan)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>7.2}x",
                    "4b. Deep @> Containment (Dovetail GIN vs SQLite)",
                    dt_gin_lookup.as_secs_f64() * 1e3,
                    sq_cont_scan.as_secs_f64() * 1e3,
                    speedup(sq_cont_scan, dt_gin_lookup)
                );
                println!("{}", "-".repeat(88));
                println!(
                    "Storage size (50K docs): Raw JSON = {:.2} MiB | SQLite JSONB = {:.2} MiB | DovetailDB DJB = {:.2} MiB ({:.1}% smaller than Raw JSON, {:.1}% smaller than SQLite JSONB!)",
                    raw_text_bytes as f64 / (1024.0 * 1024.0),
                    sq_jsonb_bytes as f64 / (1024.0 * 1024.0),
                    djb_bytes_total as f64 / (1024.0 * 1024.0),
                    (1.0 - (djb_bytes_total as f64 / raw_text_bytes as f64)) * 100.0,
                    (1.0 - (djb_bytes_total as f64 / sq_jsonb_bytes as f64)) * 100.0,
                );
                println!(
                    "Verified exact result counts: city=Trabzon -> {} rows | @> (Istanbul+vip) -> {} rows",
                    dt_path_cnt, dt_contains_scan_cnt
                );
                println!(
                    "MVCC 4-Reader + 4-Writer mixed ACID transactions completed cleanly in {:.2} ms",
                    dt_mvcc_mixed.as_secs_f64() * 1e3
                );
            }
        }
    }

    cleanup(&dt_path);
    cleanup(&sq_path);
}
