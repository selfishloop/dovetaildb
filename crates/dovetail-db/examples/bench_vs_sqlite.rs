#![cfg_attr(not(windows), allow(unused_imports, dead_code))]
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use dovetail_common::{ColumnDef, DataType, Value};
use dovetail_db::{Database, DatabaseOptions};
use dovetail_wal::SyncMode;

// ---------- Minimal Win32 dynamic loader for native C sqlite3.dll ----------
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
            let rc = (self.exec)(db, csql.as_ptr(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut());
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
    let n_rows: i64 = 100_000;
    let n_lookups: usize = 50_000;
    let n_threads: usize = 8;
    let commits_per_thread: i64 = 100;

    let dt_path = std::env::temp_dir().join("bench_dovetail.dtdb");
    let sq_path = std::env::temp_dir().join("bench_sqlite.db");
    let dt_conc_path = std::env::temp_dir().join("bench_dovetail_conc.dtdb");
    let sq_conc_path = std::env::temp_dir().join("bench_sqlite_conc.db");
    cleanup(&dt_path);
    cleanup(&sq_path);
    cleanup(&dt_conc_path);
    cleanup(&sq_conc_path);

    let cols = vec![
        ColumnDef::new("id", DataType::Int64, false),
        ColumnDef::new("score", DataType::Int64, false),
        ColumnDef::new("amount", DataType::Int64, false),
        ColumnDef::new("status", DataType::Text, false),
        ColumnDef::new("bio", DataType::Text, false),
    ];

    // Pre-generate identical dataset so data generation time is excluded from DB timings
    let mut rows: Vec<(i64, Vec<Value>)> = Vec::with_capacity(n_rows as usize);
    let statuses = ["ACTIVE", "PENDING", "VIP_USER", "ARCHIVED"];
    for i in 0..n_rows {
        let score = (i * 7919) % n_rows;
        let amount = (i % 1000) + 1;
        let status = statuses[(i as usize) & 3];
        rows.push((
            i,
            vec![
                Value::Int64(i),
                Value::Int64(score),
                Value::Int64(amount),
                Value::Text(status.into()),
                Value::Text(format!("Customer profile payload row #{:07}", i)),
            ],
        ));
    }

    // Random lookup keys (deterministic LCG)
    let mut lookup_keys = Vec::with_capacity(n_lookups);
    let mut rng: u64 = 0x1234_5678_9ABC_DEF0;
    for _ in 0..n_lookups {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        lookup_keys.push(((rng >> 33) % (n_rows as u64)) as i64);
    }

    println!("==========================================================================");
    println!("  DovetailDB (Faz 1) vs Native C SQLite (WAL) — Head-to-Head Benchmark");
    println!("  Dataset: {} rows | Buffer/Cache: 64 MiB | Release Build", n_rows);
    println!("==========================================================================\n");

    // ---------------- DovetailDB Benchmarks 1, 2, 3 ----------------
    let dt_opts = DatabaseOptions {
        buffer_pool_pages: 4096, // 64 MiB
        sync_mode: SyncMode::Normal,
        wal_prealloc_bytes: 32 * 1024 * 1024,
        ..DatabaseOptions::default()
    };
    let db = Database::open(&dt_path, dt_opts).unwrap();
    let tid = db.create_table("bench", cols.clone(), 0).unwrap();

    println!("Running DovetailDB benchmarks...");
    let t0 = Instant::now();
    db.insert_batch_i64(tid, &rows).unwrap();
    let dt_bulk = t0.elapsed();
    println!("  [DovetailDB] Bulk 100K: {:.2} ms", dt_bulk.as_secs_f64() * 1e3);

    let t0 = Instant::now();
    let mut dt_lookup_checksum: i64 = 0;
    for &k in &lookup_keys {
        dt_lookup_checksum = dt_lookup_checksum.wrapping_add(db.fast_get_i64_col(tid, k, 1).unwrap().unwrap());
    }
    let dt_point = t0.elapsed();
    println!("  [DovetailDB] 50K Point: {:.2} ms", dt_point.as_secs_f64() * 1e3);

    let t0 = Instant::now();
    let (dt_cnt, dt_sum) = db.scan_filter_sum_i64(tid, 1, 50_000, 2).unwrap();
    let dt_scan = t0.elapsed();
    println!("  [DovetailDB] 100K Scan: {:.2} ms", dt_scan.as_secs_f64() * 1e3);

    let dt_wal_bytes = db.wal_stats().wal_bytes_written;
    drop(db);

    // ---------------- DovetailDB Benchmark 4 (8-Thread Concurrent FULL Durability) ----------------
    let db_conc = Arc::new(
        Database::open(
            &dt_conc_path,
            DatabaseOptions {
                buffer_pool_pages: 4096,
                sync_mode: SyncMode::Full,
                wal_prealloc_bytes: 16 * 1024 * 1024,
                ..DatabaseOptions::default()
            },
        )
        .unwrap(),
    );
    let tid_c = db_conc.create_table("conc", cols.clone(), 0).unwrap();
    let t0 = Instant::now();
    let mut handles = Vec::new();
    for t in 0..n_threads {
        let dbc = db_conc.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..commits_per_thread {
                let id = (t as i64) * 10_000 + i;
                dbc.put_row_i64(
                    tid_c,
                    id,
                    &[
                        Value::Int64(id),
                        Value::Int64(id * 3),
                        Value::Int64(42),
                        Value::Text("ACTIVE".into()),
                        Value::Text("Concurrent durable commit row payload".into()),
                    ],
                )
                .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let dt_conc = t0.elapsed();
    let dt_conc_wal = db_conc.wal_stats();
    println!("  [DovetailDB] 8-Thread Conc (FULL): {:.2} ms ({} fsyncs)", dt_conc.as_secs_f64() * 1e3, dt_conc_wal.flushes_count);
    drop(db_conc);

    // ---------------- Native C SQLite Benchmarks ----------------
    #[cfg(windows)]
    {
        let dll = r"C:\Users\Serkan\AppData\Local\Programs\Python\Python312\DLLs\sqlite3.dll";
        if let Some(sq) = sqlite_ffi::SqliteApi::load(dll) {
            let sq = Arc::new(sq);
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
                    "CREATE TABLE bench (id INTEGER PRIMARY KEY, score INTEGER NOT NULL, amount INTEGER NOT NULL, status TEXT NOT NULL, bio TEXT NOT NULL);",
                );

                // Bench 1: Bulk Insert 100K rows in 1 transaction
                let insert_sql = CString::new("INSERT INTO bench VALUES (?1, ?2, ?3, ?4, ?5)").unwrap();
                let mut stmt: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!(
                    (sq.prepare_v2)(conn, insert_sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut()),
                    sqlite_ffi::SQLITE_OK
                );

                let t0 = Instant::now();
                sq.exec_sql(conn, "BEGIN IMMEDIATE;");
                for (pk, vals) in &rows {
                    let score = match vals[1] { Value::Int64(v) => v, _ => 0 };
                    let amount = match vals[2] { Value::Int64(v) => v, _ => 0 };
                    let status = match &vals[3] { Value::Text(s) => s.as_str(), _ => "" };
                    let bio = match &vals[4] { Value::Text(s) => s.as_str(), _ => "" };

                    (sq.bind_int64)(stmt, 1, *pk);
                    (sq.bind_int64)(stmt, 2, score);
                    (sq.bind_int64)(stmt, 3, amount);
                    (sq.bind_text)(stmt, 4, status.as_ptr() as *const c_char, status.len() as c_int, sqlite_ffi::SQLITE_TRANSIENT);
                    (sq.bind_text)(stmt, 5, bio.as_ptr() as *const c_char, bio.len() as c_int, sqlite_ffi::SQLITE_TRANSIENT);
                    assert_eq!((sq.step)(stmt), sqlite_ffi::SQLITE_DONE);
                    (sq.reset)(stmt);
                }
                sq.exec_sql(conn, "COMMIT;");
                let sq_bulk = t0.elapsed();
                println!("  [SQLite WAL] Bulk 100K: {:.2} ms", sq_bulk.as_secs_f64() * 1e3);
                (sq.finalize)(stmt);

                // Bench 2: 50K Random Point Lookups
                let sel_sql = CString::new("SELECT score FROM bench WHERE id = ?1").unwrap();
                let mut sel_stmt: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!(
                    (sq.prepare_v2)(conn, sel_sql.as_ptr(), -1, &mut sel_stmt, std::ptr::null_mut()),
                    sqlite_ffi::SQLITE_OK
                );

                let t0 = Instant::now();
                let mut sq_lookup_checksum: i64 = 0;
                for &k in &lookup_keys {
                    (sq.bind_int64)(sel_stmt, 1, k);
                    assert_eq!((sq.step)(sel_stmt), sqlite_ffi::SQLITE_ROW);
                    sq_lookup_checksum = sq_lookup_checksum.wrapping_add((sq.column_int64)(sel_stmt, 0));
                    (sq.reset)(sel_stmt);
                }
                let sq_point = t0.elapsed();
                println!("  [SQLite WAL] 50K Point: {:.2} ms", sq_point.as_secs_f64() * 1e3);
                (sq.finalize)(sel_stmt);
                assert_eq!(dt_lookup_checksum, sq_lookup_checksum, "Point lookup checksums MUST match!");

                // Bench 3: 100K Full Table Scan + Filter + Sum
                let scan_sql = CString::new("SELECT COUNT(*), SUM(amount) FROM bench WHERE score > 50000").unwrap();
                let mut scan_stmt: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!(
                    (sq.prepare_v2)(conn, scan_sql.as_ptr(), -1, &mut scan_stmt, std::ptr::null_mut()),
                    sqlite_ffi::SQLITE_OK
                );
                let t0 = Instant::now();
                assert_eq!((sq.step)(scan_stmt), sqlite_ffi::SQLITE_ROW);
                let sq_cnt = (sq.column_int64)(scan_stmt, 0) as u64;
                let sq_sum = (sq.column_int64)(scan_stmt, 1);
                let sq_scan = t0.elapsed();
                println!("  [SQLite WAL] 100K Scan: {:.2} ms", sq_scan.as_secs_f64() * 1e3);
                (sq.finalize)(scan_stmt);
                assert_eq!((dt_cnt, dt_sum), (sq_cnt, sq_sum), "Scan filter+sum MUST match!");

                (sq.close)(conn);

                // Bench 4: SQLite 8-Thread Concurrent Durable Commits (WAL + synchronous=FULL)
                {
                    let mut init_conn: *mut sqlite_ffi::Sqlite3 = std::ptr::null_mut();
                    let cpath_c = CString::new(sq_conc_path.to_str().unwrap()).unwrap();
                    assert_eq!((sq.open)(cpath_c.as_ptr(), &mut init_conn), sqlite_ffi::SQLITE_OK);
                    sq.exec_sql(init_conn, "PRAGMA journal_mode=WAL;");
                    sq.exec_sql(init_conn, "PRAGMA synchronous=FULL;");
                    sq.exec_sql(
                        init_conn,
                        "CREATE TABLE conc (id INTEGER PRIMARY KEY, score INTEGER, amount INTEGER, status TEXT, bio TEXT);",
                    );
                    (sq.close)(init_conn);

                    let t0 = Instant::now();
                    let mut sq_handles = Vec::new();
                    for t in 0..n_threads {
                        let sq_arc = sq.clone();
                        let p = sq_conc_path.to_str().unwrap().to_owned();
                        sq_handles.push(std::thread::spawn(move || {
                            let mut c: *mut sqlite_ffi::Sqlite3 = std::ptr::null_mut();
                            let cp = CString::new(p).unwrap();
                            assert_eq!((sq_arc.open)(cp.as_ptr(), &mut c), sqlite_ffi::SQLITE_OK);
                            sq_arc.exec_sql(c, "PRAGMA busy_timeout=60000;");
                            sq_arc.exec_sql(c, "PRAGMA synchronous=FULL;");

                            let sql = CString::new("INSERT OR REPLACE INTO conc VALUES (?1, ?2, 42, 'ACTIVE', 'Concurrent durable commit row payload')").unwrap();
                            let mut st: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                            assert_eq!((sq_arc.prepare_v2)(c, sql.as_ptr(), -1, &mut st, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);

                            for i in 0..commits_per_thread {
                                let id = (t as i64) * 10_000 + i;
                                (sq_arc.bind_int64)(st, 1, id);
                                (sq_arc.bind_int64)(st, 2, id * 3);
                                let rc = (sq_arc.step)(st);
                                assert_eq!(rc, sqlite_ffi::SQLITE_DONE, "SQLite concurrent commit failed with rc={}", rc);
                                (sq_arc.reset)(st);
                            }
                            (sq_arc.finalize)(st);
                            (sq_arc.close)(c);
                        }));
                    }
                    for h in sq_handles {
                        h.join().unwrap();
                    }
                    let sq_conc = t0.elapsed();

                    let speedup = |sq_d: std::time::Duration, dt_d: std::time::Duration| -> f64 {
                        sq_d.as_secs_f64() / dt_d.as_secs_f64()
                    };

                    println!(
                        "{:<42} | {:>12} | {:>12} | {:>10}",
                        "Benchmark (Apples-to-Apples)", "DovetailDB", "SQLite WAL", "Speedup"
                    );
                    println!("{}", "-".repeat(86));
                    println!(
                        "{:<42} | {:>9.2} ms | {:>9.2} ms | {:>8.2}x",
                        "1. Bulk Insert 100K rows (WAL+NORMAL)",
                        dt_bulk.as_secs_f64() * 1e3,
                        sq_bulk.as_secs_f64() * 1e3,
                        speedup(sq_bulk, dt_bulk)
                    );
                    println!(
                        "{:<42} | {:>9.2} ms | {:>9.2} ms | {:>8.2}x",
                        "2. 50K Random Point Lookups (PK FastPath)",
                        dt_point.as_secs_f64() * 1e3,
                        sq_point.as_secs_f64() * 1e3,
                        speedup(sq_point, dt_point)
                    );
                    println!(
                        "{:<42} | {:>9.2} ms | {:>9.2} ms | {:>8.2}x",
                        "3. 100K Full Scan + Filter + SUM",
                        dt_scan.as_secs_f64() * 1e3,
                        sq_scan.as_secs_f64() * 1e3,
                        speedup(sq_scan, dt_scan)
                    );
                    println!(
                        "{:<42} | {:>9.2} ms | {:>9.2} ms | {:>8.2}x",
                        "4. 8-Thread 800 Durable Commits (WAL+FULL)",
                        dt_conc.as_secs_f64() * 1e3,
                        sq_conc.as_secs_f64() * 1e3,
                        speedup(sq_conc, dt_conc)
                    );
                    println!("{}", "-".repeat(86));
                    println!(
                        "Verified exact query equivalence: scan count={}, sum={}, lookup checksum={}",
                        dt_cnt, dt_sum, dt_lookup_checksum
                    );
                    println!(
                        "DovetailDB WAL efficiency: 100K rows WAL = {:.2} MiB | 8-Thread Group Commit: {} txns merged into {} fsyncs!",
                        dt_wal_bytes as f64 / (1024.0 * 1024.0),
                        dt_conc_wal.batches_merged,
                        dt_conc_wal.flushes_count
                    );
                }
            }
        } else {
            println!("Could not load sqlite3.dll; printing DovetailDB numbers only:");
            println!("Bulk 100K: {:?}", dt_bulk);
            println!("50K Point: {:?}", dt_point);
            println!("100K Scan: {:?}", dt_scan);
            println!("8-Thread Conc: {:?}", dt_conc);
        }
    }

    cleanup(&dt_path);
    cleanup(&sq_path);
    cleanup(&dt_conc_path);
    cleanup(&sq_conc_path);
}
