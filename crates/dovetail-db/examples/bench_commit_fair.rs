// Fair, reproducible commit benchmark: DovetailDB vs native SQLite (WAL + FULL).
// Features:
//  - Equivalent WAL + FULL durability, 64 MiB cache, 32 MiB WAL checkpoint threshold
//  - 1 writer (1 x 400 commits) and 8 concurrent writers (8 x 50 = 400 commits)
//  - Connections & prepared statements created OUTSIDE the timer on both engines
//  - Common Arc<Barrier> start; timer stops at the last durable commit confirmation
//  - Close + checkpoint measured separately
//  - Full reopen from disk verifying EVERY ID, worker, and payload after EVERY run
//  - Alternating A/B and B/A order in isolated child processes for exact Peak & Live RSS
//  - Per-commit latency percentiles (p50 / p95 / p99)

#[cfg(not(windows))]
fn main() {
    eprintln!("bench_commit_fair currently uses Win32 DLL/memory APIs (Windows x64).");
}

#[cfg(windows)]
fn main() {
    win::main_entry();
}

#[cfg(windows)]
mod win {
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::process::Command;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Instant;

    use dovetail_common::Value;
    use dovetail_db::{Connection, Database, DatabaseOptions};
    use dovetail_wal::SyncMode;

    const TOTAL_TXNS: usize = 400;
    const CACHE_BYTES: usize = 64 * 1024 * 1024; // 64 MiB
    const DT_BUFFER_PAGES: usize = CACHE_BYTES / 16384; // 4096 x 16 KiB
    const WAL_CKPT_BYTES: u64 = 32 * 1024 * 1024; // 32 MiB (SQLite: 8192 x 4 KiB pages)

    const SQLITE_OK: c_int = 0;
    const SQLITE_BUSY: c_int = 5;
    const SQLITE_LOCKED: c_int = 6;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_CHECKPOINT_TRUNCATE: c_int = 3;

    #[repr(C)]
    struct ProcessMemoryCounters {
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
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
        fn LoadLibraryA(name: *const c_char) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    fn process_rss_mib() -> (f64, f64) {
        unsafe {
            let mut pmc = std::mem::zeroed::<ProcessMemoryCounters>();
            pmc.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
            let ok = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb);
            assert!(ok != 0, "K32GetProcessMemoryInfo failed");
            (
                pmc.working_set_size as f64 / (1024.0 * 1024.0),
                pmc.peak_working_set_size as f64 / (1024.0 * 1024.0),
            )
        }
    }

    unsafe fn load_sym<T>(module: *mut c_void, name: &str) -> T {
        let c = CString::new(name).unwrap();
        let ptr = GetProcAddress(module, c.as_ptr());
        assert!(!ptr.is_null(), "Missing symbol: {}", name);
        std::mem::transmute_copy(&ptr)
    }

    #[derive(Clone, Copy)]
    struct SqliteApi {
        initialize: unsafe extern "C" fn() -> c_int,
        libversion: unsafe extern "C" fn() -> *const c_char,
        open: unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int,
        close: unsafe extern "C" fn(*mut c_void) -> c_int,
        exec: unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            *mut c_void,
            *mut c_void,
            *mut *mut c_char,
        ) -> c_int,
        prepare_v2: unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            c_int,
            *mut *mut c_void,
            *mut *const c_char,
        ) -> c_int,
        bind_int64: unsafe extern "C" fn(*mut c_void, c_int, i64) -> c_int,
        bind_text: unsafe extern "C" fn(
            *mut c_void,
            c_int,
            *const c_char,
            c_int,
            isize,
        ) -> c_int,
        step: unsafe extern "C" fn(*mut c_void) -> c_int,
        reset: unsafe extern "C" fn(*mut c_void) -> c_int,
        finalize: unsafe extern "C" fn(*mut c_void) -> c_int,
        col_int64: unsafe extern "C" fn(*mut c_void, c_int) -> i64,
        col_text: unsafe extern "C" fn(*mut c_void, c_int) -> *const u8,
        col_bytes: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
        wal_checkpoint_v2: unsafe extern "C" fn(
            *mut c_void,
            *const c_char,
            c_int,
            *mut c_int,
            *mut c_int,
        ) -> c_int,
    }
    unsafe impl Send for SqliteApi {}
    unsafe impl Sync for SqliteApi {}

    unsafe fn load_sqlite() -> SqliteApi {
        let candidates = [
            r"C:\Users\Serkan\AppData\Local\Programs\Python\Python312\DLLs\sqlite3.dll",
            "sqlite3.dll",
        ];
        let mut m = std::ptr::null_mut();
        for p in candidates {
            let c = CString::new(p).unwrap();
            m = LoadLibraryA(c.as_ptr());
            if !m.is_null() {
                break;
            }
        }
        assert!(!m.is_null(), "Failed to load sqlite3.dll");
        let api = SqliteApi {
            initialize: load_sym(m, "sqlite3_initialize"),
            libversion: load_sym(m, "sqlite3_libversion"),
            open: load_sym(m, "sqlite3_open"),
            close: load_sym(m, "sqlite3_close"),
            exec: load_sym(m, "sqlite3_exec"),
            prepare_v2: load_sym(m, "sqlite3_prepare_v2"),
            bind_int64: load_sym(m, "sqlite3_bind_int64"),
            bind_text: load_sym(m, "sqlite3_bind_text"),
            step: load_sym(m, "sqlite3_step"),
            reset: load_sym(m, "sqlite3_reset"),
            finalize: load_sym(m, "sqlite3_finalize"),
            col_int64: load_sym(m, "sqlite3_column_int64"),
            col_text: load_sym(m, "sqlite3_column_text"),
            col_bytes: load_sym(m, "sqlite3_column_bytes"),
            wal_checkpoint_v2: load_sym(m, "sqlite3_wal_checkpoint_v2"),
        };
        assert_eq!((api.initialize)(), SQLITE_OK);
        api
    }

    fn cleanup(p: &str) {
        for ext in ["", ".dtwal", ".lock", ".dtdwb", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", p, ext));
        }
    }

    fn expected_payload(id: i64, worker: i64) -> String {
        format!("txn_row_{:06}_w{:02}_durable_payload", id, worker)
    }

    fn percentile(sorted: &[f64], p: f64) -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    #[derive(Debug, Clone)]
    struct RunMetrics {
        engine: String,
        writers: usize,
        total_ms: f64,
        p50_ms: f64,
        p95_ms: f64,
        p99_ms: f64,
        close_ckpt_ms: f64,
        live_rss_mib: f64,
        peak_rss_mib: f64,
        retries: usize,
        verified_rows: usize,
    }

    fn run_dovetail_worker(writers: usize, txns_per_writer: usize, run_tag: &str) -> RunMetrics {
        let db_path = std::env::temp_dir()
            .join(format!("dt_fair_commit_{}_{}.dtdb", run_tag, std::process::id()))
            .to_string_lossy()
            .into_owned();
        cleanup(&db_path);

        let opts = DatabaseOptions {
            buffer_pool_pages: DT_BUFFER_PAGES,
            sync_mode: SyncMode::Full,
            wal_checkpoint_threshold_bytes: WAL_CKPT_BYTES,
            ..Default::default()
        };

        let db = Arc::new(Database::open(&db_path, opts.clone()).unwrap());
        db.execute_sql(
            "CREATE TABLE events (id BIGINT PRIMARY KEY, worker BIGINT NOT NULL, payload TEXT NOT NULL);",
        )
        .unwrap();

        let barrier = Arc::new(Barrier::new(writers + 1));
        let mut handles = Vec::with_capacity(writers);

        for w in 0..writers {
            let db_c = db.clone();
            let bar = barrier.clone();
            handles.push(thread::spawn(move || {
                // Prepare connection & statements OUTSIDE the timer
                let mut conn = Connection::new(db_c);
                let prep_ins = conn
                    .prepare("INSERT INTO events (id, worker, payload) VALUES ($1, $2, $3)")
                    .unwrap();
                let mut lats_ms = Vec::with_capacity(txns_per_writer);
                let mut retries = 0usize;

                let base_id = (w * txns_per_writer) as i64 + 1;
                let payloads: Vec<String> = (0..txns_per_writer)
                    .map(|i| expected_payload(base_id + i as i64, w as i64))
                    .collect();

                // Synchronized start barrier
                bar.wait();

                for i in 0..txns_per_writer {
                    let id = base_id + i as i64;
                    let t0 = Instant::now();
                    loop {
                        conn.begin().unwrap();
                        let res = conn.execute_prepared(
                            &prep_ins,
                            &[
                                Value::Int64(id),
                                Value::Int64(w as i64),
                                Value::Text(payloads[i].clone()),
                            ],
                        );
                        match res.and_then(|_| conn.commit()) {
                            Ok(_) => break,
                            Err(_) => {
                                let _ = conn.rollback();
                                retries += 1;
                                thread::yield_now();
                            }
                        }
                    }
                    lats_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                }
                (lats_ms, retries, conn)
            }));
        }

        // Release all workers simultaneously and measure until LAST durable commit
        barrier.wait();
        let t_start = Instant::now();

        let mut all_lats = Vec::with_capacity(writers * txns_per_writer);
        let mut total_retries = 0usize;
        let mut conns = Vec::with_capacity(writers);
        for h in handles {
            let (lats, r, conn) = h.join().unwrap();
            all_lats.extend(lats);
            total_retries += r;
            conns.push(conn);
        }
        let total_ms = t_start.elapsed().as_secs_f64() * 1000.0;
        let (live_rss_mib, peak_rss_mib) = process_rss_mib();

        // Measure checkpoint + close SEPARATELY
        let t_close = Instant::now();
        drop(conns);
        db.checkpoint().unwrap();
        drop(db);
        let close_ckpt_ms = t_close.elapsed().as_secs_f64() * 1000.0;

        // Reopen from disk and verify ALL IDs, workers, and payloads!
        let db2 = Database::open(&db_path, opts).unwrap();
        let res = db2
            .execute_sql("SELECT id, worker, payload FROM events ORDER BY id ASC;")
            .unwrap();
        let expected_total = writers * txns_per_writer;
        assert_eq!(res.rows.len(), expected_total, "DovetailDB row count mismatch after reopen");
        for (idx, row) in res.rows.iter().enumerate() {
            let exp_id = (idx as i64) + 1;
            let exp_w = (idx / txns_per_writer) as i64;
            let exp_p = expected_payload(exp_id, exp_w);
            assert_eq!(row[0], Value::Int64(exp_id), "DovetailDB ID mismatch");
            assert_eq!(row[1], Value::Int64(exp_w), "DovetailDB worker mismatch");
            assert_eq!(row[2], Value::Text(exp_p), "DovetailDB payload mismatch");
        }
        drop(db2);
        cleanup(&db_path);

        all_lats.sort_by(|a, b| a.partial_cmp(b).unwrap());
        RunMetrics {
            engine: "DovetailDB".into(),
            writers,
            total_ms,
            p50_ms: percentile(&all_lats, 0.50),
            p95_ms: percentile(&all_lats, 0.95),
            p99_ms: percentile(&all_lats, 0.99),
            close_ckpt_ms,
            live_rss_mib,
            peak_rss_mib,
            retries: total_retries,
            verified_rows: expected_total,
        }
    }

    fn run_sqlite_worker(writers: usize, txns_per_writer: usize, run_tag: &str) -> RunMetrics {
        let sq = unsafe { load_sqlite() };
        let db_path = std::env::temp_dir()
            .join(format!("sq_fair_commit_{}_{}.sqlite", run_tag, std::process::id()))
            .to_string_lossy()
            .into_owned();
        cleanup(&db_path);

        let cpath = CString::new(db_path.clone()).unwrap();
        let init_sql = CString::new(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA cache_size=-65536; PRAGMA wal_autocheckpoint=8192; PRAGMA busy_timeout=60000; CREATE TABLE events (id INTEGER PRIMARY KEY, worker INTEGER NOT NULL, payload TEXT NOT NULL);",
        )
        .unwrap();
        unsafe {
            let mut db0: *mut c_void = std::ptr::null_mut();
            assert_eq!((sq.open)(cpath.as_ptr(), &mut db0), SQLITE_OK);
            assert_eq!(
                (sq.exec)(db0, init_sql.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()),
                SQLITE_OK
            );
            assert_eq!((sq.close)(db0), SQLITE_OK);
        }

        let barrier = Arc::new(Barrier::new(writers + 1));
        let mut handles = Vec::with_capacity(writers);

        for w in 0..writers {
            let bar = barrier.clone();
            let path_c = db_path.clone();
            handles.push(thread::spawn(move || unsafe {
                // Open connection & prepare ALL statements OUTSIDE the timer
                let cp = CString::new(path_c).unwrap();
                let mut db: *mut c_void = std::ptr::null_mut();
                assert_eq!((sq.open)(cp.as_ptr(), &mut db), SQLITE_OK);
                let pragmas = CString::new(
                    "PRAGMA busy_timeout=60000; PRAGMA synchronous=FULL; PRAGMA cache_size=-65536; PRAGMA wal_autocheckpoint=8192;",
                )
                .unwrap();
                loop {
                    let rc = (sq.exec)(
                        db,
                        pragmas.as_ptr(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    );
                    if rc == SQLITE_BUSY || rc == SQLITE_LOCKED {
                        thread::yield_now();
                        continue;
                    }
                    assert_eq!(rc, SQLITE_OK);
                    break;
                }

                let mut st_begin: *mut c_void = std::ptr::null_mut();
                let mut st_ins: *mut c_void = std::ptr::null_mut();
                let mut st_commit: *mut c_void = std::ptr::null_mut();
                let mut st_rb: *mut c_void = std::ptr::null_mut();

                let s_begin = CString::new("BEGIN IMMEDIATE").unwrap();
                let s_ins = CString::new("INSERT INTO events (id, worker, payload) VALUES (?1, ?2, ?3)").unwrap();
                let s_commit = CString::new("COMMIT").unwrap();
                let s_rb = CString::new("ROLLBACK").unwrap();

                assert_eq!((sq.prepare_v2)(db, s_begin.as_ptr(), -1, &mut st_begin, std::ptr::null_mut()), SQLITE_OK);
                assert_eq!((sq.prepare_v2)(db, s_ins.as_ptr(), -1, &mut st_ins, std::ptr::null_mut()), SQLITE_OK);
                assert_eq!((sq.prepare_v2)(db, s_commit.as_ptr(), -1, &mut st_commit, std::ptr::null_mut()), SQLITE_OK);
                assert_eq!((sq.prepare_v2)(db, s_rb.as_ptr(), -1, &mut st_rb, std::ptr::null_mut()), SQLITE_OK);

                let base_id = (w * txns_per_writer) as i64 + 1;
                let payloads: Vec<CString> = (0..txns_per_writer)
                    .map(|i| CString::new(expected_payload(base_id + i as i64, w as i64)).unwrap())
                    .collect();

                let mut lats_ms = Vec::with_capacity(txns_per_writer);
                let mut retries = 0usize;

                bar.wait();

                for i in 0..txns_per_writer {
                    let id = base_id + i as i64;
                    let t0 = Instant::now();
                    loop {
                        let rc_b = (sq.step)(st_begin);
                        (sq.reset)(st_begin);
                        if rc_b == SQLITE_BUSY || rc_b == SQLITE_LOCKED {
                            retries += 1;
                            thread::yield_now();
                            continue;
                        }
                        assert_eq!(rc_b, SQLITE_DONE, "BEGIN IMMEDIATE failed rc={}", rc_b);

                        (sq.bind_int64)(st_ins, 1, id);
                        (sq.bind_int64)(st_ins, 2, w as i64);
                        (sq.bind_text)(st_ins, 3, payloads[i].as_ptr(), payloads[i].as_bytes().len() as c_int, 0);
                        let rc_i = (sq.step)(st_ins);
                        (sq.reset)(st_ins);
                        if rc_i == SQLITE_BUSY || rc_i == SQLITE_LOCKED {
                            let _ = (sq.step)(st_rb);
                            (sq.reset)(st_rb);
                            retries += 1;
                            thread::yield_now();
                            continue;
                        }
                        assert_eq!(rc_i, SQLITE_DONE, "INSERT failed rc={}", rc_i);

                        let rc_c = (sq.step)(st_commit);
                        (sq.reset)(st_commit);
                        if rc_c == SQLITE_BUSY || rc_c == SQLITE_LOCKED {
                            let _ = (sq.step)(st_rb);
                            (sq.reset)(st_rb);
                            retries += 1;
                            thread::yield_now();
                            continue;
                        }
                        assert_eq!(rc_c, SQLITE_DONE, "COMMIT failed rc={}", rc_c);
                        break;
                    }
                    lats_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                }

                (lats_ms, retries, db as usize, st_begin as usize, st_ins as usize, st_commit as usize, st_rb as usize)
            }));
        }

        barrier.wait();
        let t_start = Instant::now();

        let mut all_lats = Vec::with_capacity(writers * txns_per_writer);
        let mut total_retries = 0usize;
        let mut cleanup_ptrs = Vec::with_capacity(writers);
        for h in handles {
            let (lats, r, dbp, sb, si, sc, sr) = h.join().unwrap();
            all_lats.extend(lats);
            total_retries += r;
            cleanup_ptrs.push((dbp, sb, si, sc, sr));
        }
        let total_ms = t_start.elapsed().as_secs_f64() * 1000.0;
        let (live_rss_mib, peak_rss_mib) = process_rss_mib();

        // Measure checkpoint + close SEPARATELY
        let t_close = Instant::now();
        unsafe {
            for (idx, (dbp, sb, si, sc, sr)) in cleanup_ptrs.into_iter().enumerate() {
                let db = dbp as *mut c_void;
                (sq.finalize)(sb as *mut c_void);
                (sq.finalize)(si as *mut c_void);
                (sq.finalize)(sc as *mut c_void);
                (sq.finalize)(sr as *mut c_void);
                if idx + 1 == writers {
                    let mut nlog = 0;
                    let mut nckpt = 0;
                    let _ = (sq.wal_checkpoint_v2)(db, std::ptr::null(), SQLITE_CHECKPOINT_TRUNCATE, &mut nlog, &mut nckpt);
                }
                assert_eq!((sq.close)(db), SQLITE_OK);
            }
        }
        let close_ckpt_ms = t_close.elapsed().as_secs_f64() * 1000.0;

        // Reopen from disk and verify ALL IDs, workers, and payloads!
        let expected_total = writers * txns_per_writer;
        unsafe {
            let mut db2: *mut c_void = std::ptr::null_mut();
            assert_eq!((sq.open)(cpath.as_ptr(), &mut db2), SQLITE_OK);
            let q = CString::new("SELECT id, worker, payload FROM events ORDER BY id ASC").unwrap();
            let mut st: *mut c_void = std::ptr::null_mut();
            assert_eq!((sq.prepare_v2)(db2, q.as_ptr(), -1, &mut st, std::ptr::null_mut()), SQLITE_OK);
            let mut count = 0usize;
            while (sq.step)(st) == SQLITE_ROW {
                let id = (sq.col_int64)(st, 0);
                let worker = (sq.col_int64)(st, 1);
                let len = (sq.col_bytes)(st, 2) as usize;
                let ptr = (sq.col_text)(st, 2);
                let payload = std::str::from_utf8(std::slice::from_raw_parts(ptr, len)).unwrap();
                let exp_id = (count as i64) + 1;
                let exp_w = (count / txns_per_writer) as i64;
                let exp_p = expected_payload(exp_id, exp_w);
                assert_eq!(id, exp_id, "SQLite ID mismatch");
                assert_eq!(worker, exp_w, "SQLite worker mismatch");
                assert_eq!(payload, exp_p, "SQLite payload mismatch");
                count += 1;
            }
            assert_eq!(count, expected_total, "SQLite row count mismatch after reopen");
            (sq.finalize)(st);
            assert_eq!((sq.close)(db2), SQLITE_OK);
        }
        cleanup(&db_path);

        all_lats.sort_by(|a, b| a.partial_cmp(b).unwrap());
        RunMetrics {
            engine: "SQLite".into(),
            writers,
            total_ms,
            p50_ms: percentile(&all_lats, 0.50),
            p95_ms: percentile(&all_lats, 0.95),
            p99_ms: percentile(&all_lats, 0.99),
            close_ckpt_ms,
            live_rss_mib,
            peak_rss_mib,
            retries: total_retries,
            verified_rows: expected_total,
        }
    }

    fn spawn_worker(engine: &str, writers: usize, txns_per_writer: usize, tag: &str) -> RunMetrics {
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args(["--worker", engine, &writers.to_string(), &txns_per_writer.to_string(), tag])
            .output()
            .expect("failed to spawn worker");
        assert!(
            out.status.success(),
            "worker {} {}W failed: stderr={}",
            engine,
            writers,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout
            .lines()
            .find(|l| l.starts_with("RESULT|"))
            .expect("missing RESULT line");
        let p: Vec<&str> = line.split('|').collect();
        RunMetrics {
            engine: p[1].into(),
            writers: p[2].parse().unwrap(),
            total_ms: p[3].parse().unwrap(),
            p50_ms: p[4].parse().unwrap(),
            p95_ms: p[5].parse().unwrap(),
            p99_ms: p[6].parse().unwrap(),
            close_ckpt_ms: p[7].parse().unwrap(),
            live_rss_mib: p[8].parse().unwrap(),
            peak_rss_mib: p[9].parse().unwrap(),
            retries: p[10].parse().unwrap(),
            verified_rows: p[11].parse().unwrap(),
        }
    }

    pub fn main_entry() {
        let args: Vec<String> = std::env::args().collect();
        if args.get(1).map(|s| s.as_str()) == Some("--worker") {
            let engine = &args[2];
            let writers: usize = args[3].parse().unwrap();
            let txns_per_writer: usize = args[4].parse().unwrap();
            let tag = &args[5];
            let m = if engine == "dovetail" {
                run_dovetail_worker(writers, txns_per_writer, tag)
            } else {
                run_sqlite_worker(writers, txns_per_writer, tag)
            };
            println!(
                "RESULT|{}|{}|{:.3}|{:.3}|{:.3}|{:.3}|{:.3}|{:.2}|{:.2}|{}|{}",
                m.engine,
                m.writers,
                m.total_ms,
                m.p50_ms,
                m.p95_ms,
                m.p99_ms,
                m.close_ckpt_ms,
                m.live_rss_mib,
                m.peak_rss_mib,
                m.retries,
                m.verified_rows
            );
            return;
        }

        let sq = unsafe { load_sqlite() };
        let sq_ver = unsafe { CStr::from_ptr((sq.libversion)()).to_string_lossy().into_owned() };

        println!("=== Fair A/B Commit Benchmark (Windows x64) ===");
        println!("SQLite version      : {} (WAL + synchronous=FULL, cache_size=-65536 [64 MiB], wal_autocheckpoint=8192 [32 MiB], busy_timeout=60000ms, BEGIN IMMEDIATE)", sq_ver);
        println!("DovetailDB config   : WAL + SyncMode::Full, buffer_pool_pages=4096 [64 MiB], wal_checkpoint_threshold=32 MiB");
        println!("Workloads           : 1W (1 x 400 = 400 txns) and 8W (8 x 50 = 400 txns); alternating A/B then B/A; isolated process per run; full reopen ID+value check.");
        println!();

        for &(writers, per_w) in &[(1usize, TOTAL_TXNS), (8usize, TOTAL_TXNS / 8)] {
            println!("--- {} Writer(s) ({} x {} = {} durable commits) ---", writers, writers, per_w, writers * per_w);
            // Round 1: A -> B (DovetailDB then SQLite)
            let dt1 = spawn_worker("dovetail", writers, per_w, &format!("w{}_ab", writers));
            let sq1 = spawn_worker("sqlite", writers, per_w, &format!("w{}_ab", writers));
            // Round 2: B -> A (SQLite then DovetailDB)
            let sq2 = spawn_worker("sqlite", writers, per_w, &format!("w{}_ba", writers));
            let dt2 = spawn_worker("dovetail", writers, per_w, &format!("w{}_ba", writers));

            let print_row = |label: &str, m: &RunMetrics| {
                println!(
                    "  {:<18} | total {:8.2} ms | p50 {:6.3} | p95 {:6.3} | p99 {:6.3} ms | ckpt+close {:6.2} ms | RSS live/peak {:5.2}/{:5.2} MiB | retries {} | verified {}",
                    label, m.total_ms, m.p50_ms, m.p95_ms, m.p99_ms, m.close_ckpt_ms, m.live_rss_mib, m.peak_rss_mib, m.retries, m.verified_rows
                );
            };
            print_row("R1(A->B) Dovetail", &dt1);
            print_row("R1(A->B) SQLite", &sq1);
            print_row("R2(B->A) SQLite", &sq2);
            print_row("R2(B->A) Dovetail", &dt2);

            let dt_avg = (dt1.total_ms + dt2.total_ms) / 2.0;
            let sq_avg = (sq1.total_ms + sq2.total_ms) / 2.0;
            let ratio_r1 = sq1.total_ms / dt1.total_ms;
            let ratio_r2 = sq2.total_ms / dt2.total_ms;
            let ratio_avg = sq_avg / dt_avg;
            println!(
                "  >> Matched same-machine ratio (SQLite/Dovetail): R1={:.2}x, R2={:.2}x, Mean={:.2}x (DT mean {:.2} ms vs SQLite mean {:.2} ms)\n",
                ratio_r1, ratio_r2, ratio_avg, dt_avg, sq_avg
            );
        }
    }
}
