#![cfg_attr(not(windows), allow(unused_imports, dead_code))]
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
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
    pub const SQLITE_BUSY: c_int = 5;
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

        pub unsafe fn open_wal(&self, path: &str, sync_full: bool) -> *mut Sqlite3 {
            let mut conn: *mut Sqlite3 = std::ptr::null_mut();
            let cpath = CString::new(path).unwrap();
            assert_eq!((self.open)(cpath.as_ptr(), &mut conn), SQLITE_OK);
            self.exec_sql(conn, "PRAGMA busy_timeout=30000;");
            self.exec_sql(conn, "PRAGMA journal_mode=WAL;");
            self.exec_sql(
                conn,
                if sync_full {
                    "PRAGMA synchronous=FULL;"
                } else {
                    "PRAGMA synchronous=NORMAL;"
                },
            );
            self.exec_sql(conn, "PRAGMA cache_size=-65536;");
            conn
        }

        pub unsafe fn exec_sql(&self, db: *mut Sqlite3, sql: &str) {
            let csql = CString::new(sql).unwrap();
            loop {
                let rc = (self.exec)(
                    db,
                    csql.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                if rc == SQLITE_OK {
                    return;
                }
                if rc == SQLITE_BUSY {
                    std::thread::yield_now();
                    continue;
                }
                let msg = CStr::from_ptr((self.errmsg)(db)).to_string_lossy();
                panic!("SQLite exec failed ({}): {} for SQL: {}", rc, msg, sql);
            }
        }

        pub unsafe fn prepare(&self, db: *mut Sqlite3, sql: &str) -> *mut Sqlite3Stmt {
            let csql = CString::new(sql).unwrap();
            let mut st: *mut Sqlite3Stmt = std::ptr::null_mut();
            assert_eq!(
                (self.prepare_v2)(db, csql.as_ptr(), -1, &mut st, std::ptr::null_mut()),
                SQLITE_OK
            );
            st
        }
    }
}

fn cleanup(base: &PathBuf) {
    let _ = std::fs::remove_file(base);
    for suffix in [".dtwal", ".lock", "-wal", "-shm"] {
        let mut s = base.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn print_row(name: &str, dt: Duration, sq: Duration, ops: u64, unit: &str) {
    let dt_ms = ms(dt);
    let sq_ms = ms(sq);
    let ratio = sq_ms / dt_ms.max(0.0001);
    let dt_rate = (ops as f64) / dt.as_secs_f64().max(1e-9);
    let sq_rate = (ops as f64) / sq.as_secs_f64().max(1e-9);
    let winner = if ratio >= 1.0 {
        format!("DovetailDB {:.2}x faster", ratio)
    } else {
        format!("SQLite {:.2}x faster", 1.0 / ratio)
    };
    println!(
        "{:<46} | {:>8.2} ms ({:>8.0} {}) | {:>8.2} ms ({:>8.0} {}) | {}",
        name, dt_ms, dt_rate, unit, sq_ms, sq_rate, unit, winner
    );
}

#[cfg(not(windows))]
fn main() {
    println!("bench_txn_vs_sqlite loads sqlite3.dll on Windows.");
}

#[cfg(windows)]
fn main() {
    let tmp = std::env::temp_dir();
    let dt_full_path = tmp.join("bench_txn_dt_full.dtdb");
    let dt_norm_path = tmp.join("bench_txn_dt_norm.dtdb");
    let sq_full_path = tmp.join("bench_txn_sq_full.db");
    let sq_norm_path = tmp.join("bench_txn_sq_norm.db");
    for p in [&dt_full_path, &dt_norm_path, &sq_full_path, &sq_norm_path] {
        cleanup(p);
    }

    #[cfg(windows)]
    let sq = {
        let dll = r"C:\Users\Serkan\AppData\Local\Programs\Python\Python312\DLLs\sqlite3.dll";
        Arc::new(
            sqlite_ffi::SqliteApi::load(dll)
                .expect("Could not load native sqlite3.dll for apples-to-apples benchmark"),
        )
    };
    #[cfg(windows)]
    let sq_ver = unsafe { CStr::from_ptr((sq.libversion)()).to_string_lossy().into_owned() };

    println!("========================================================================================================================");
    println!("  DovetailDB (SQL Connection MVCC + Group Commit WAL) vs Native C SQLite v{} (WAL)", sq_ver);
    println!("  Fair Apples-to-Apples Transaction Benchmark | Release Build | 64 MiB Buffer/Cache");
    println!("========================================================================================================================\n");

    // =========================================================================
    // Setup FULL-sync databases (1,000 accounts)
    // =========================================================================
    let dt_full = Arc::new(
        Database::open(
            &dt_full_path,
            DatabaseOptions {
                buffer_pool_pages: 4096,
                sync_mode: SyncMode::Full,
                wal_prealloc_bytes: 32 * 1024 * 1024,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    dt_full
        .execute_sql("CREATE TABLE accounts (id BIGINT PRIMARY KEY, balance BIGINT);")
        .unwrap();
    {
        let mut c = Connection::new(dt_full.clone());
        c.begin().unwrap();
        let ins = c
            .prepare("INSERT INTO accounts VALUES ($1, $2)")
            .unwrap();
        for i in 0..1000i64 {
            c.execute_prepared(&ins, &[Value::Int64(i), Value::Int64(100_000)])
                .unwrap();
        }
        c.commit().unwrap();
    }

    let sq_full_str = sq_full_path.to_string_lossy().into_owned();
    unsafe {
        let c = sq.open_wal(&sq_full_str, true);
        sq.exec_sql(
            c,
            "CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER NOT NULL);",
        );
        let ins = sq.prepare(c, "INSERT INTO accounts VALUES (?1, ?2);");
        sq.exec_sql(c, "BEGIN IMMEDIATE;");
        for i in 0..1000i64 {
            (sq.bind_int64)(ins, 1, i);
            (sq.bind_int64)(ins, 2, 100_000);
            assert_eq!((sq.step)(ins), sqlite_ffi::SQLITE_DONE);
            (sq.reset)(ins);
        }
        sq.exec_sql(c, "COMMIT;");
        (sq.finalize)(ins);
        (sq.close)(c);
    }

    // -------------------------------------------------------------------------
    // T1: Single-Thread Durable Transfers (200x BEGIN + 2 UPDATEs + COMMIT, FULL fsync)
    // -------------------------------------------------------------------------
    let t1_txns: i64 = 200;
    let dt_t1 = {
        let mut c = Connection::new(dt_full.clone());
        let debit = c
            .prepare("UPDATE accounts SET balance = balance - 10 WHERE id = $1")
            .unwrap();
        let credit = c
            .prepare("UPDATE accounts SET balance = balance + 10 WHERE id = $1")
            .unwrap();
        let t0 = Instant::now();
        for i in 0..t1_txns {
            let from = (i * 2) % 1000;
            let to = (i * 2 + 1) % 1000;
            c.begin().unwrap();
            c.execute_prepared(&debit, &[Value::Int64(from)]).unwrap();
            c.execute_prepared(&credit, &[Value::Int64(to)]).unwrap();
            c.commit().unwrap();
        }
        t0.elapsed()
    };

    let sq_t1 = unsafe {
        let c = sq.open_wal(&sq_full_str, true);
        let debit = sq.prepare(c, "UPDATE accounts SET balance = balance - 10 WHERE id = ?1;");
        let credit = sq.prepare(c, "UPDATE accounts SET balance = balance + 10 WHERE id = ?1;");
        let t0 = Instant::now();
        for i in 0..t1_txns {
            let from = (i * 2) % 1000;
            let to = (i * 2 + 1) % 1000;
            sq.exec_sql(c, "BEGIN IMMEDIATE;");
            (sq.bind_int64)(debit, 1, from);
            assert_eq!((sq.step)(debit), sqlite_ffi::SQLITE_DONE);
            (sq.reset)(debit);
            (sq.bind_int64)(credit, 1, to);
            assert_eq!((sq.step)(credit), sqlite_ffi::SQLITE_DONE);
            (sq.reset)(credit);
            sq.exec_sql(c, "COMMIT;");
        }
        let elapsed = t0.elapsed();
        (sq.finalize)(debit);
        (sq.finalize)(credit);
        (sq.close)(c);
        elapsed
    };

    // -------------------------------------------------------------------------
    // T2: 8 Concurrent Writer Threads Durable Transfers (8 x 50 = 400 FULL-fsync txns!)
    // -------------------------------------------------------------------------
    let threads = 8usize;
    let txns_per_thread = 50i64;
    let dt_t2 = {
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for tidx in 0..threads {
            let d = dt_full.clone();
            handles.push(std::thread::spawn(move || {
                let mut c = Connection::new(d);
                let debit = c
                    .prepare("UPDATE accounts SET balance = balance - 10 WHERE id = $1")
                    .unwrap();
                let credit = c
                    .prepare("UPDATE accounts SET balance = balance + 10 WHERE id = $1")
                    .unwrap();
                let base = (tidx as i64) * 100;
                for i in 0..txns_per_thread {
                    let from = base + (i % 50);
                    let to = base + 50 + (i % 50);
                    c.begin().unwrap();
                    c.execute_prepared(&debit, &[Value::Int64(from)]).unwrap();
                    c.execute_prepared(&credit, &[Value::Int64(to)]).unwrap();
                    c.commit().unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        t0.elapsed()
    };

    let sq_t2 = {
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for tidx in 0..threads {
            let api = sq.clone();
            let path = sq_full_str.clone();
            handles.push(std::thread::spawn(move || unsafe {
                let c = api.open_wal(&path, true);
                let debit =
                    api.prepare(c, "UPDATE accounts SET balance = balance - 10 WHERE id = ?1;");
                let credit =
                    api.prepare(c, "UPDATE accounts SET balance = balance + 10 WHERE id = ?1;");
                let base = (tidx as i64) * 100;
                for i in 0..txns_per_thread {
                    let from = base + (i % 50);
                    let to = base + 50 + (i % 50);
                    api.exec_sql(c, "BEGIN IMMEDIATE;");
                    (api.bind_int64)(debit, 1, from);
                    assert_eq!((api.step)(debit), sqlite_ffi::SQLITE_DONE);
                    (api.reset)(debit);
                    (api.bind_int64)(credit, 1, to);
                    assert_eq!((api.step)(credit), sqlite_ffi::SQLITE_DONE);
                    (api.reset)(credit);
                    api.exec_sql(c, "COMMIT;");
                }
                (api.finalize)(debit);
                (api.finalize)(credit);
                (api.close)(c);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        t0.elapsed()
    };

    // -------------------------------------------------------------------------
    // T6: Mixed MVCC (4 Reader Threads + 4 Durable Writer Threads, FULL fsync)
    // -------------------------------------------------------------------------
    let dt_t6 = {
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..4 {
            let d = dt_full.clone();
            handles.push(std::thread::spawn(move || {
                let mut c = Connection::new(d);
                let q_sum = c.prepare("SELECT SUM(balance) FROM accounts").unwrap();
                let q_pt = c.prepare("SELECT balance FROM accounts WHERE id = $1").unwrap();
                for i in 0..30i64 {
                    c.begin().unwrap();
                    let r = c.execute_prepared(&q_sum, &[]).unwrap();
                    // Conservation of money invariant!
                    assert_eq!(r.rows[0][0], Value::Int64(100_000_000));
                    let _ = c.execute_prepared(&q_pt, &[Value::Int64((i * 17) % 1000)]).unwrap();
                    c.commit().unwrap();
                }
            }));
        }
        for w in 0..4 {
            let d = dt_full.clone();
            handles.push(std::thread::spawn(move || {
                let mut c = Connection::new(d);
                let debit = c
                    .prepare("UPDATE accounts SET balance = balance - 5 WHERE id = $1")
                    .unwrap();
                let credit = c
                    .prepare("UPDATE accounts SET balance = balance + 5 WHERE id = $1")
                    .unwrap();
                let base = (w as i64) * 200;
                for i in 0..50i64 {
                    c.begin().unwrap();
                    c.execute_prepared(&debit, &[Value::Int64(base + i)]).unwrap();
                    c.execute_prepared(&credit, &[Value::Int64(base + 100 + i)])
                        .unwrap();
                    c.commit().unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        t0.elapsed()
    };

    let sq_t6 = {
        let t0 = Instant::now();
        let mut handles = Vec::new();
        for _ in 0..4 {
            let api = sq.clone();
            let path = sq_full_str.clone();
            handles.push(std::thread::spawn(move || unsafe {
                let c = api.open_wal(&path, true);
                let q_sum = api.prepare(c, "SELECT SUM(balance) FROM accounts;");
                let q_pt = api.prepare(c, "SELECT balance FROM accounts WHERE id = ?1;");
                for i in 0..30i64 {
                    api.exec_sql(c, "BEGIN;");
                    assert_eq!((api.step)(q_sum), sqlite_ffi::SQLITE_ROW);
                    let sum = (api.column_int64)(q_sum, 0);
                    assert_eq!(sum, 100_000_000);
                    (api.reset)(q_sum);
                    (api.bind_int64)(q_pt, 1, (i * 17) % 1000);
                    assert_eq!((api.step)(q_pt), sqlite_ffi::SQLITE_ROW);
                    (api.reset)(q_pt);
                    api.exec_sql(c, "COMMIT;");
                }
                (api.finalize)(q_sum);
                (api.finalize)(q_pt);
                (api.close)(c);
            }));
        }
        for w in 0..4 {
            let api = sq.clone();
            let path = sq_full_str.clone();
            handles.push(std::thread::spawn(move || unsafe {
                let c = api.open_wal(&path, true);
                let debit =
                    api.prepare(c, "UPDATE accounts SET balance = balance - 5 WHERE id = ?1;");
                let credit =
                    api.prepare(c, "UPDATE accounts SET balance = balance + 5 WHERE id = ?1;");
                let base = (w as i64) * 200;
                for i in 0..50i64 {
                    api.exec_sql(c, "BEGIN IMMEDIATE;");
                    (api.bind_int64)(debit, 1, base + i);
                    assert_eq!((api.step)(debit), sqlite_ffi::SQLITE_DONE);
                    (api.reset)(debit);
                    (api.bind_int64)(credit, 1, base + 100 + i);
                    assert_eq!((api.step)(credit), sqlite_ffi::SQLITE_DONE);
                    (api.reset)(credit);
                    api.exec_sql(c, "COMMIT;");
                }
                (api.finalize)(debit);
                (api.finalize)(credit);
                (api.close)(c);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        t0.elapsed()
    };

    drop(dt_full);

    // =========================================================================
    // Setup NORMAL-sync databases (T3 Bulk Txn, T4 Savepoints, T5 Rollbacks)
    // =========================================================================
    let dt_norm = Arc::new(
        Database::open(
            &dt_norm_path,
            DatabaseOptions {
                buffer_pool_pages: 4096,
                sync_mode: SyncMode::Normal,
                wal_prealloc_bytes: 32 * 1024 * 1024,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    dt_norm
        .execute_sql("CREATE TABLE tx_log (id BIGINT PRIMARY KEY, val BIGINT, note TEXT);")
        .unwrap();

    let sq_norm_str = sq_norm_path.to_string_lossy().into_owned();
    let sq_norm = unsafe {
        let c = sq.open_wal(&sq_norm_str, false);
        sq.exec_sql(
            c,
            "CREATE TABLE tx_log (id INTEGER PRIMARY KEY, val INTEGER, note TEXT);",
        );
        c
    };

    // -------------------------------------------------------------------------
    // T3: Bulk Explicit Transaction (10,000 INSERTs inside 1 BEGIN..COMMIT)
    // -------------------------------------------------------------------------
    let bulk_n: i64 = 10_000;
    let payload = "order_event_payload";
    let dt_t3 = {
        let mut c = Connection::new(dt_norm.clone());
        let ins = c
            .prepare("INSERT INTO tx_log VALUES ($1, $2, $3)")
            .unwrap();
        let t0 = Instant::now();
        c.begin().unwrap();
        let mut row_params = [Value::Int64(0), Value::Int64(0), Value::Text(payload.into())];
        for i in 0..bulk_n {
            row_params[0] = Value::Int64(i);
            row_params[1] = Value::Int64(i * 10);
            c.execute_prepared(&ins, &row_params).unwrap();
        }
        c.commit().unwrap();
        t0.elapsed()
    };

    let sq_t3 = unsafe {
        let ins = sq.prepare(sq_norm, "INSERT INTO tx_log VALUES (?1, ?2, ?3);");
        let t0 = Instant::now();
        sq.exec_sql(sq_norm, "BEGIN IMMEDIATE;");
        for i in 0..bulk_n {
            (sq.bind_int64)(ins, 1, i);
            (sq.bind_int64)(ins, 2, i * 10);
            (sq.bind_text)(
                ins,
                3,
                payload.as_ptr() as *const c_char,
                payload.len() as c_int,
                sqlite_ffi::SQLITE_STATIC,
            );
            assert_eq!((sq.step)(ins), sqlite_ffi::SQLITE_DONE);
            (sq.reset)(ins);
        }
        sq.exec_sql(sq_norm, "COMMIT;");
        let elapsed = t0.elapsed();
        (sq.finalize)(ins);
        elapsed
    };

    // -------------------------------------------------------------------------
    // T4: Nested SAVEPOINT + ROLLBACK TO SAVEPOINT (1,000 cycles inside 1 txn)
    // -------------------------------------------------------------------------
    let sp_cycles: i64 = 1_000;
    let dt_t4 = {
        let mut c = Connection::new(dt_norm.clone());
        let ins = c
            .prepare("INSERT INTO tx_log VALUES ($1, $2, $3)")
            .unwrap();
        let upd = c
            .prepare("UPDATE tx_log SET val = val + 1 WHERE id = $1")
            .unwrap();
        let t0 = Instant::now();
        c.begin().unwrap();
        for i in 0..sp_cycles {
            let pk = 50_000 + i;
            c.savepoint("sp1").unwrap();
            c.execute_prepared(
                &ins,
                &[Value::Int64(pk), Value::Int64(i), Value::Text("tmp".into())],
            )
            .unwrap();
            c.execute_prepared(&upd, &[Value::Int64(pk)]).unwrap();
            c.rollback_to_savepoint("sp1").unwrap();
            c.release_savepoint("sp1").unwrap();
        }
        c.commit().unwrap();
        t0.elapsed()
    };

    let sq_t4 = unsafe {
        let ins = sq.prepare(sq_norm, "INSERT INTO tx_log VALUES (?1, ?2, ?3);");
        let upd = sq.prepare(sq_norm, "UPDATE tx_log SET val = val + 1 WHERE id = ?1;");
        let t0 = Instant::now();
        sq.exec_sql(sq_norm, "BEGIN IMMEDIATE;");
        for i in 0..sp_cycles {
            let pk = 50_000 + i;
            sq.exec_sql(sq_norm, "SAVEPOINT sp1;");
            (sq.bind_int64)(ins, 1, pk);
            (sq.bind_int64)(ins, 2, i);
            (sq.bind_text)(
                ins,
                3,
                "tmp".as_ptr() as *const c_char,
                3,
                sqlite_ffi::SQLITE_STATIC,
            );
            assert_eq!((sq.step)(ins), sqlite_ffi::SQLITE_DONE);
            (sq.reset)(ins);
            (sq.bind_int64)(upd, 1, pk);
            assert_eq!((sq.step)(upd), sqlite_ffi::SQLITE_DONE);
            (sq.reset)(upd);
            sq.exec_sql(sq_norm, "ROLLBACK TO SAVEPOINT sp1;");
            sq.exec_sql(sq_norm, "RELEASE SAVEPOINT sp1;");
        }
        sq.exec_sql(sq_norm, "COMMIT;");
        let elapsed = t0.elapsed();
        (sq.finalize)(ins);
        (sq.finalize)(upd);
        elapsed
    };

    // -------------------------------------------------------------------------
    // T5: Full Transaction ROLLBACK (20 x 500 INSERTs + ROLLBACK = 10,000 undone rows)
    // -------------------------------------------------------------------------
    let rb_rounds = 20i64;
    let rb_rows = 500i64;
    let dt_t5 = {
        let mut c = Connection::new(dt_norm.clone());
        let ins = c
            .prepare("INSERT INTO tx_log VALUES ($1, $2, $3)")
            .unwrap();
        let t0 = Instant::now();
        let mut row_params = [Value::Int64(0), Value::Int64(0), Value::Text("abort".into())];
        for r in 0..rb_rounds {
            c.begin().unwrap();
            for i in 0..rb_rows {
                let pk = 100_000 + r * 1000 + i;
                row_params[0] = Value::Int64(pk);
                row_params[1] = Value::Int64(i);
                c.execute_prepared(&ins, &row_params).unwrap();
            }
            c.rollback().unwrap();
        }
        t0.elapsed()
    };

    let sq_t5 = unsafe {
        let ins = sq.prepare(sq_norm, "INSERT INTO tx_log VALUES (?1, ?2, ?3);");
        let t0 = Instant::now();
        for r in 0..rb_rounds {
            sq.exec_sql(sq_norm, "BEGIN IMMEDIATE;");
            for i in 0..rb_rows {
                let pk = 100_000 + r * 1000 + i;
                (sq.bind_int64)(ins, 1, pk);
                (sq.bind_int64)(ins, 2, i);
                (sq.bind_text)(
                    ins,
                    3,
                    "abort".as_ptr() as *const c_char,
                    5,
                    sqlite_ffi::SQLITE_STATIC,
                );
                assert_eq!((sq.step)(ins), sqlite_ffi::SQLITE_DONE);
                (sq.reset)(ins);
            }
            sq.exec_sql(sq_norm, "ROLLBACK;");
        }
        let elapsed = t0.elapsed();
        (sq.finalize)(ins);
        elapsed
    };

    unsafe {
        (sq.close)(sq_norm);
    }
    drop(dt_norm);

    // =========================================================================
    // Summary Table
    // =========================================================================
    println!(
        "{:<46} | {:<25} | {:<25} | {}",
        "Transaction Workload", "DovetailDB", "SQLite (WAL)", "Comparison"
    );
    println!("{}", "-".repeat(120));
    print_row("T1: 1-Thread Durable Transfer (200x FULL)", dt_t1, sq_t1, t1_txns as u64, "tx/s");
    print_row(
        "T2: 8-Thread Durable Transfer (400x FULL)",
        dt_t2,
        sq_t2,
        (threads as u64) * (txns_per_thread as u64),
        "tx/s",
    );
    print_row(
        "T3: Bulk Explicit Txn (10k INSERTs, NORMAL)",
        dt_t3,
        sq_t3,
        bulk_n as u64,
        "op/s",
    );
    print_row(
        "T4: SAVEPOINT + ROLLBACK TO (1k cycles)",
        dt_t4,
        sq_t4,
        sp_cycles as u64,
        "sp/s",
    );
    print_row(
        "T5: Full ROLLBACK (20 x 500 rows undone)",
        dt_t5,
        sq_t5,
        (rb_rounds * rb_rows) as u64,
        "op/s",
    );
    print_row(
        "T6: Mixed MVCC (4 Readers + 4 FULL Writers)",
        dt_t6,
        sq_t6,
        (4 * 30 + 4 * 50) as u64,
        "tx/s",
    );
    println!();

    for p in [&dt_full_path, &dt_norm_path, &sq_full_path, &sq_norm_path] {
        cleanup(p);
    }
}
