#![cfg_attr(not(windows), allow(unused_imports, dead_code))]
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::time::Instant;

use dovetail_common::{ColumnDef, DataType, Value};
use dovetail_db::{Database, DatabaseOptions};
use dovetail_wal::SyncMode;

#[cfg(windows)]
mod sqlite_ffi {
    use super::*;

    pub const SQLITE_OK: c_int = 0;
    pub const SQLITE_ROW: c_int = 100;
    pub const SQLITE_DONE: c_int = 101;
    pub const SQLITE_TRANSIENT: isize = -1;

    pub enum Sqlite3 {}
    pub enum Sqlite3Stmt {}

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
    }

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
                assert_eq!(init(), SQLITE_OK);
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
                let err = CStr::from_ptr((self.errmsg)(db)).to_string_lossy();
                panic!("SQLite exec failed ({}): {} for SQL: {}", rc, err, sql);
            }
        }
    }
}

fn build_corpus(n: usize) -> Vec<(i64, String)> {
    let topics = [
        "database storage engine indexing query planner optimizer",
        "distributed systems consensus raft replication failover",
        "networking kernel epoll async socket zero copy buffer",
        "cryptography chacha20 poly1305 authenticated encryption",
        "compiler llvm register allocation vectorized simd loop",
        "machine learning tensor matrix quantization inference",
        "cloud kubernetes container scheduler microservice mesh",
        "frontend browser webassembly canvas rendering pipeline",
        "analytics columnar parquet compression arrow batching",
        "embedded firmware microcontroller flash sector wear",
    ];
    let cities = [
        "ankara", "izmir", "bursa", "antalya", "trabzon", "konya", "adana", "gaziantep",
    ];
    let mut docs = Vec::with_capacity(n);
    for i in 0..n {
        let id = (i + 1) as i64;
        let base = topics[i % topics.len()];
        let city = if i % 25 == 0 { "istanbul" } else { cities[i % cities.len()] };
        let extra = if i % 100 == 0 {
            "dovetaildb rust group commit wal mvcc snapshot isolation"
        } else if i % 40 == 0 {
            "rust wal transaction durability btree page cache"
        } else if i % 20 == 0 {
            "sqlite embedded relational sql index scan"
        } else {
            "general engineering architecture benchmark performance notes"
        };
        let body = format!(
            "article {} region {} {} {} version {}",
            id,
            city,
            base,
            extra,
            i % 17
        );
        docs.push((id, body));
    }
    docs
}

fn main() {
    let n_docs = 50_000usize;
    println!("===================================================================================");
    println!("  DovetailDB (FTS + BM25) vs Native C SQLite 3.49.1 (FTS5) — Head-to-Head Benchmark");
    println!("  Dataset: {} documents | Buffer/Cache: 64 MiB | Release Build", n_docs);
    println!("===================================================================================\n");

    let docs = build_corpus(n_docs);

    let tmp = std::env::temp_dir();
    let dt_path = tmp.join("dovetail_fts_bench.dtdb");
    let sq_path = tmp.join("sqlite_fts5_bench.db");
    for p in [
        &dt_path,
        &dt_path.with_extension("dtdb.dtwal"),
        &dt_path.with_extension("dtdb.lock"),
        &sq_path,
        &sq_path.with_extension("db-wal"),
        &sq_path.with_extension("db-shm"),
    ] {
        let _ = std::fs::remove_file(p);
    }

    // ---------- 1. DovetailDB FTS ----------
    let db = Database::open(
        &dt_path,
        DatabaseOptions {
            buffer_pool_pages: 4096,
            sync_mode: SyncMode::Normal,
            wal_prealloc_bytes: 32 * 1024 * 1024,
            wal_checkpoint_threshold_bytes: 0,
            ..DatabaseOptions::default()
        },
    )
    .unwrap();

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

    let batch: Vec<(i64, Vec<Value>)> = docs
        .iter()
        .map(|(id, body)| (*id, vec![Value::Int64(*id), Value::Text(body.clone())]))
        .collect();
    db.insert_batch_i64(tid, &batch).unwrap();

    let t0 = Instant::now();
    db.create_fts_index(tid, "idx_articles_fts", 1).unwrap();
    let dt_build = t0.elapsed();

    // Warmup & measure 20 iterations for sub-ms queries
    let iters = 20u32;

    // Q1: Multi-term AND (`rust wal`)
    let dt_q1_cnt = db.query_fts(tid, "idx_articles_fts", "rust wal").unwrap().len();
    let t0 = Instant::now();
    for _ in 0..iters {
        let _ = db.query_fts(tid, "idx_articles_fts", "rust wal").unwrap();
    }
    let dt_q1 = t0.elapsed() / iters;

    // Q2: Selective Prefix + Term (`dovetail* istanbul`)
    let dt_q2_cnt = db
        .query_fts(tid, "idx_articles_fts", "dovetail* istanbul")
        .unwrap()
        .len();
    let t0 = Instant::now();
    for _ in 0..iters {
        let _ = db
            .query_fts(tid, "idx_articles_fts", "dovetail* istanbul")
            .unwrap();
    }
    let dt_q2 = t0.elapsed() / iters;

    // Q3: Top-20 BM25 Ranked Search via SQL (`WHERE body @@ 'rust wal' ORDER BY fts_rank(...) DESC LIMIT 20`)
    let q3_stmt = db
        .prepare("SELECT id FROM articles WHERE body @@ 'rust wal' ORDER BY fts_rank(body, 'rust wal') DESC LIMIT 20")
        .unwrap();
    let dt_q3_cnt = db.execute_prepared(&q3_stmt, &[]).unwrap().rows.len();
    let t0 = Instant::now();
    for _ in 0..iters {
        let _ = db.execute_prepared(&q3_stmt, &[]).unwrap();
    }
    let dt_q3_sql = t0.elapsed() / iters;

    // Q3b: Top-20 BM25 Ranked Search via direct corpus BM25 index API
    let t0 = Instant::now();
    for _ in 0..iters {
        let mut h = db.query_fts(tid, "idx_articles_fts", "rust wal").unwrap();
        h.truncate(20);
    }
    let dt_q3_idx = t0.elapsed() / iters;

    // Q4: Exact Phrase Search (`"group commit"`)
    let dt_q4_cnt = db
        .query_fts(tid, "idx_articles_fts", "\"group commit\"")
        .unwrap()
        .len();
    let t0 = Instant::now();
    for _ in 0..iters {
        let _ = db
            .query_fts(tid, "idx_articles_fts", "\"group commit\"")
            .unwrap();
    }
    let dt_q4 = t0.elapsed() / iters;

    // ---------- 2. Native C SQLite 3.49.1 FTS5 ----------
    #[cfg(windows)]
    {
        let dll = r"C:\Users\Serkan\AppData\Local\Programs\Python\Python312\DLLs\sqlite3.dll";
        if let Some(sq) = sqlite_ffi::SqliteApi::load(dll) {
            unsafe {
                let ver = CStr::from_ptr((sq.libversion)()).to_string_lossy();
                println!("Loaded native SQLite C library: v{} (FTS5)\n", ver);

                let mut conn: *mut sqlite_ffi::Sqlite3 = std::ptr::null_mut();
                let cpath = CString::new(sq_path.to_str().unwrap()).unwrap();
                assert_eq!((sq.open)(cpath.as_ptr(), &mut conn), sqlite_ffi::SQLITE_OK);
                sq.exec_sql(conn, "PRAGMA journal_mode=WAL;");
                sq.exec_sql(conn, "PRAGMA synchronous=NORMAL;");
                sq.exec_sql(conn, "PRAGMA cache_size=-65536;");
                sq.exec_sql(conn, "CREATE TABLE articles (id INTEGER PRIMARY KEY, body TEXT NOT NULL);");

                // Load base table first so index build timing is apples-to-apples!
                let ins_sql = CString::new("INSERT INTO articles VALUES (?1, ?2)").unwrap();
                let mut ins_stmt: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!(
                    (sq.prepare_v2)(conn, ins_sql.as_ptr(), -1, &mut ins_stmt, std::ptr::null_mut()),
                    sqlite_ffi::SQLITE_OK
                );
                sq.exec_sql(conn, "BEGIN IMMEDIATE;");
                for (id, body) in &docs {
                    (sq.bind_int64)(ins_stmt, 1, *id);
                    (sq.bind_text)(
                        ins_stmt,
                        2,
                        body.as_ptr() as *const c_char,
                        body.len() as c_int,
                        sqlite_ffi::SQLITE_TRANSIENT,
                    );
                    assert_eq!((sq.step)(ins_stmt), sqlite_ffi::SQLITE_DONE);
                    (sq.reset)(ins_stmt);
                }
                sq.exec_sql(conn, "COMMIT;");
                (sq.finalize)(ins_stmt);

                // Measure FTS5 virtual table index build from existing articles
                let t0 = Instant::now();
                sq.exec_sql(
                    conn,
                    "CREATE VIRTUAL TABLE articles_fts USING fts5(body, content='articles', content_rowid='id');",
                );
                sq.exec_sql(
                    conn,
                    "INSERT INTO articles_fts(articles_fts) VALUES('rebuild');",
                );
                let sq_build = t0.elapsed();

                let run_sq_query = |sql: &str| -> (usize, std::time::Duration) {
                    let csql = CString::new(sql).unwrap();
                    let mut st: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                    assert_eq!(
                        (sq.prepare_v2)(conn, csql.as_ptr(), -1, &mut st, std::ptr::null_mut()),
                        sqlite_ffi::SQLITE_OK
                    );
                    let mut cnt = 0usize;
                    while (sq.step)(st) == sqlite_ffi::SQLITE_ROW {
                        let _ = (sq.column_int64)(st, 0);
                        cnt += 1;
                    }
                    (sq.reset)(st);

                    let t0 = Instant::now();
                    for _ in 0..iters {
                        while (sq.step)(st) == sqlite_ffi::SQLITE_ROW {
                            let _ = (sq.column_int64)(st, 0);
                        }
                        (sq.reset)(st);
                    }
                    let avg = t0.elapsed() / iters;
                    (sq.finalize)(st);
                    (cnt, avg)
                };

                let (sq_q1_cnt, sq_q1) = run_sq_query(
                    "SELECT rowid FROM articles_fts WHERE articles_fts MATCH 'rust AND wal'",
                );
                let (sq_q2_cnt, sq_q2) = run_sq_query(
                    "SELECT rowid FROM articles_fts WHERE articles_fts MATCH 'dovetail* AND istanbul'",
                );
                let (sq_q3_cnt, sq_q3) = run_sq_query(
                    "SELECT rowid FROM articles_fts WHERE articles_fts MATCH 'rust AND wal' ORDER BY bm25(articles_fts) LIMIT 20",
                );
                let (sq_q4_cnt, sq_q4) = run_sq_query(
                    "SELECT rowid FROM articles_fts WHERE articles_fts MATCH '\"group commit\"'",
                );

                assert_eq!(dt_q1_cnt, sq_q1_cnt, "Q1 count mismatch");
                assert_eq!(dt_q2_cnt, sq_q2_cnt, "Q2 count mismatch");
                assert_eq!(dt_q3_cnt, sq_q3_cnt, "Q3 count mismatch");
                assert_eq!(dt_q4_cnt, sq_q4_cnt, "Q4 count mismatch");

                let sp = |a: std::time::Duration, b: std::time::Duration| a.as_secs_f64() / b.as_secs_f64();

                println!(
                    "{:<48} | {:>11} | {:>11} | {:>9}",
                    "FTS Benchmark (50K Docs vs SQLite FTS5)", "DovetailDB", "SQLite FTS5", "Speedup"
                );
                println!("{}", "-".repeat(88));
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>8.2}x",
                    "1. Build Full-Text Inverted Index (50K docs)",
                    dt_build.as_secs_f64() * 1e3,
                    sq_build.as_secs_f64() * 1e3,
                    sp(sq_build, dt_build)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>8.2}x",
                    "2. Multi-Term AND Search ('rust wal')",
                    dt_q1.as_secs_f64() * 1e3,
                    sq_q1.as_secs_f64() * 1e3,
                    sp(sq_q1, dt_q1)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>8.2}x",
                    "3. Prefix + Term ('dovetail* istanbul')",
                    dt_q2.as_secs_f64() * 1e3,
                    sq_q2.as_secs_f64() * 1e3,
                    sp(sq_q2, dt_q2)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>8.2}x",
                    "4a. Top-20 BM25 Ranked (Direct Corpus Index)",
                    dt_q3_idx.as_secs_f64() * 1e3,
                    sq_q3.as_secs_f64() * 1e3,
                    sp(sq_q3, dt_q3_idx)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>8.2}x",
                    "4b. Top-20 BM25 Ranked (Prepared SQL)",
                    dt_q3_sql.as_secs_f64() * 1e3,
                    sq_q3.as_secs_f64() * 1e3,
                    sp(sq_q3, dt_q3_sql)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>8.2}x",
                    "5. Exact Phrase Search ('\"group commit\"')",
                    dt_q4.as_secs_f64() * 1e3,
                    sq_q4.as_secs_f64() * 1e3,
                    sp(sq_q4, dt_q4)
                );
                println!("{}", "-".repeat(88));
                println!(
                    "Verified exact FTS counts: 'rust wal'={} | 'dovetail* istanbul'={} | Top-20={} | '\"group commit\"'={}",
                    dt_q1_cnt, dt_q2_cnt, dt_q3_cnt, dt_q4_cnt
                );

                (sq.close)(conn);
            }
        }
    }

    drop(db);
    for p in [
        &dt_path,
        &dt_path.with_extension("dtdb.dtwal"),
        &dt_path.with_extension("dtdb.lock"),
        &sq_path,
        &sq_path.with_extension("db-wal"),
        &sq_path.with_extension("db-shm"),
    ] {
        let _ = std::fs::remove_file(p);
    }
}
