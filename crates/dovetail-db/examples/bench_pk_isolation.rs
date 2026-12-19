// Isolates 1,000 PK point-read costs at the raw C-ABI boundary:
//   dovetail_ffi.dll (`dt_prepare` / `dt_bind_int64` / `dt_step` / `dt_column_*` / `dt_reset`)
//   vs native `sqlite3.dll` (`sqlite3_prepare_v2` / `sqlite3_bind_int64` / `sqlite3_step` / `sqlite3_column_*` / `sqlite3_reset`)
// Measures Prepare, Execute (bind+step+reset), and Result Extraction separately with identical output checksums.

#[cfg(not(windows))]
fn main() {
    eprintln!("bench_pk_isolation currently targets Windows x64 DLL loading.");
}

#[cfg(windows)]
fn main() {
    win::run();
}

#[cfg(windows)]
mod win {
    use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};
    use std::time::Instant;

    const DT_OK: c_int = 0;
    const DT_ROW: c_int = 100;
    const DT_DONE: c_int = 101;
    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(name: *const c_char) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    unsafe fn load_sym<T>(module: *mut c_void, name: &str) -> T {
        let c = CString::new(name).unwrap();
        let ptr = GetProcAddress(module, c.as_ptr());
        assert!(!ptr.is_null(), "Missing symbol: {}", name);
        std::mem::transmute_copy(&ptr)
    }

    struct DtApi {
        open_opts: unsafe extern "C" fn(*const c_char, usize, c_int, *mut *mut c_void) -> c_int,
        close: unsafe extern "C" fn(*mut c_void) -> c_int,
        exec: unsafe extern "C" fn(*mut c_void, *const c_char, *mut u64) -> c_int,
        prepare: unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut c_void) -> c_int,
        bind_int64: unsafe extern "C" fn(*mut c_void, c_int, i64) -> c_int,
        step: unsafe extern "C" fn(*mut c_void) -> c_int,
        reset: unsafe extern "C" fn(*mut c_void) -> c_int,
        finalize: unsafe extern "C" fn(*mut c_void) -> c_int,
        col_int64: unsafe extern "C" fn(*mut c_void, c_int) -> i64,
        col_double: unsafe extern "C" fn(*mut c_void, c_int) -> c_double,
        col_text: unsafe extern "C" fn(*mut c_void, c_int, *mut usize) -> *const c_char,
    }

    struct SqliteApi {
        initialize: unsafe extern "C" fn() -> c_int,
        libversion: unsafe extern "C" fn() -> *const c_char,
        open: unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int,
        close: unsafe extern "C" fn(*mut c_void) -> c_int,
        exec: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void, *mut c_void, *mut *mut c_char) -> c_int,
        prepare_v2: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut *mut c_void, *mut *const c_char) -> c_int,
        bind_int64: unsafe extern "C" fn(*mut c_void, c_int, i64) -> c_int,
        step: unsafe extern "C" fn(*mut c_void) -> c_int,
        reset: unsafe extern "C" fn(*mut c_void) -> c_int,
        finalize: unsafe extern "C" fn(*mut c_void) -> c_int,
        col_int64: unsafe extern "C" fn(*mut c_void, c_int) -> i64,
        col_double: unsafe extern "C" fn(*mut c_void, c_int) -> c_double,
        col_text: unsafe extern "C" fn(*mut c_void, c_int) -> *const u8,
        col_bytes: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    }

    unsafe fn load_dt() -> DtApi {
        let dll = CString::new(r"D:\Vibeprojects\dovetaildb\target\release\dovetail_ffi.dll").unwrap();
        let m = LoadLibraryA(dll.as_ptr());
        assert!(!m.is_null(), "Failed to load dovetail_ffi.dll");
        DtApi {
            open_opts: load_sym(m, "dt_open_with_options"),
            close: load_sym(m, "dt_close"),
            exec: load_sym(m, "dt_exec"),
            prepare: load_sym(m, "dt_prepare"),
            bind_int64: load_sym(m, "dt_bind_int64"),
            step: load_sym(m, "dt_step"),
            reset: load_sym(m, "dt_reset"),
            finalize: load_sym(m, "dt_finalize"),
            col_int64: load_sym(m, "dt_column_int64"),
            col_double: load_sym(m, "dt_column_double"),
            col_text: load_sym(m, "dt_column_text"),
        }
    }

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
            step: load_sym(m, "sqlite3_step"),
            reset: load_sym(m, "sqlite3_reset"),
            finalize: load_sym(m, "sqlite3_finalize"),
            col_int64: load_sym(m, "sqlite3_column_int64"),
            col_double: load_sym(m, "sqlite3_column_double"),
            col_text: load_sym(m, "sqlite3_column_text"),
            col_bytes: load_sym(m, "sqlite3_column_bytes"),
        };
        assert_eq!((api.initialize)(), SQLITE_OK);
        api
    }

    fn cleanup(p: &str) {
        for ext in ["", ".dtwal", ".lock", ".dtdwb", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", p, ext));
        }
    }

    pub fn run() {
        const N_ROWS: i64 = 10_000;
        const N_READS: usize = 1_000;
        const REPS: usize = 5;

        // Deterministic shuffled 1,000 PKs in 1..=10_000
        let mut keys = Vec::with_capacity(N_READS);
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..N_READS {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            keys.push(((x % (N_ROWS as u64)) + 1) as i64);
        }

        let dt_path = std::env::temp_dir().join("dt_pk_iso.dtdb").to_string_lossy().into_owned();
        let sq_path = std::env::temp_dir().join("sq_pk_iso.sqlite").to_string_lossy().into_owned();
        cleanup(&dt_path);
        cleanup(&sq_path);

        unsafe {
            let dt = load_dt();
            let sq = load_sqlite();
            let sq_ver = CStr::from_ptr((sq.libversion)()).to_string_lossy().into_owned();
            println!("=== C-ABI PK Read Isolation (Windows x64) ===");
            println!("SQLite version: {} | Rows: {} | Lookups/rep: {} | Median of {} reps", sq_ver, N_ROWS, N_READS, REPS);

            // Seed DovetailDB (WAL + FULL, 64 MiB cache = 4096 pages)
            let dt_cpath = CString::new(dt_path.clone()).unwrap();
            let mut dt_db: *mut c_void = std::ptr::null_mut();
            assert_eq!((dt.open_opts)(dt_cpath.as_ptr(), 4096, 1, &mut dt_db), DT_OK);
            let mut aff = 0u64;
            let ddl = CString::new("CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT, score DOUBLE);").unwrap();
            assert_eq!((dt.exec)(dt_db, ddl.as_ptr(), &mut aff), DT_OK);
            let mut batch = String::from("BEGIN;");
            for i in 1..=N_ROWS {
                batch.push_str(&format!(
                    "INSERT INTO items VALUES ({}, 'item_payload_{:05}', {:.2});",
                    i,
                    i,
                    (i as f64) * 0.5
                ));
            }
            batch.push_str("COMMIT;");
            let cbatch = CString::new(batch).unwrap();
            assert_eq!((dt.exec)(dt_db, cbatch.as_ptr(), &mut aff), DT_OK);

            // Seed SQLite (WAL + FULL, 64 MiB cache = -65536 KiB)
            let sq_cpath = CString::new(sq_path.clone()).unwrap();
            let mut sq_db: *mut c_void = std::ptr::null_mut();
            assert_eq!((sq.open)(sq_cpath.as_ptr(), &mut sq_db), SQLITE_OK);
            let sq_init = CString::new(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA cache_size=-65536; CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, score REAL);",
            )
            .unwrap();
            assert_eq!(
                (sq.exec)(sq_db, sq_init.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()),
                SQLITE_OK
            );
            let mut sq_batch = String::from("BEGIN;");
            for i in 1..=N_ROWS {
                sq_batch.push_str(&format!(
                    "INSERT INTO items VALUES ({}, 'item_payload_{:05}', {:.2});",
                    i,
                    i,
                    (i as f64) * 0.5
                ));
            }
            sq_batch.push_str("COMMIT;");
            let csq_batch = CString::new(sq_batch).unwrap();
            assert_eq!(
                (sq.exec)(sq_db, csq_batch.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()),
                SQLITE_OK
            );

            let dt_sql = CString::new("SELECT id, name, score FROM items WHERE id = $1").unwrap();
            let sq_sql = CString::new("SELECT id, name, score FROM items WHERE id = ?1").unwrap();

            // Warm cache identically on both engines
            {
                let mut s: *mut c_void = std::ptr::null_mut();
                assert_eq!((dt.prepare)(dt_db, dt_sql.as_ptr(), &mut s), DT_OK);
                for &k in &keys {
                    (dt.bind_int64)(s, 1, k);
                    assert_eq!((dt.step)(s), DT_ROW);
                    (dt.reset)(s);
                }
                (dt.finalize)(s);

                let mut ss: *mut c_void = std::ptr::null_mut();
                assert_eq!((sq.prepare_v2)(sq_db, sq_sql.as_ptr(), -1, &mut ss, std::ptr::null_mut()), SQLITE_OK);
                for &k in &keys {
                    (sq.bind_int64)(ss, 1, k);
                    assert_eq!((sq.step)(ss), SQLITE_ROW);
                    (sq.reset)(ss);
                }
                (sq.finalize)(ss);
            }

            let median = |v: &mut Vec<f64>| {
                v.sort_by(|a, b| a.partial_cmp(b).unwrap());
                v[v.len() / 2]
            };

            // Stage 1: 1,000x prepare + finalize ONLY
            let (mut dt_prep, mut sq_prep) = (Vec::new(), Vec::new());
            for _ in 0..REPS {
                let t0 = Instant::now();
                for _ in 0..N_READS {
                    let mut s: *mut c_void = std::ptr::null_mut();
                    assert_eq!((dt.prepare)(dt_db, dt_sql.as_ptr(), &mut s), DT_OK);
                    (dt.finalize)(s);
                }
                dt_prep.push(t0.elapsed().as_secs_f64() * 1000.0);

                let t1 = Instant::now();
                for _ in 0..N_READS {
                    let mut ss: *mut c_void = std::ptr::null_mut();
                    assert_eq!((sq.prepare_v2)(sq_db, sq_sql.as_ptr(), -1, &mut ss, std::ptr::null_mut()), SQLITE_OK);
                    (sq.finalize)(ss);
                }
                sq_prep.push(t1.elapsed().as_secs_f64() * 1000.0);
            }

            // Stage 2: Reused statement, 1,000x bind + step(ROW) + reset ONLY (no column fetch)
            let (mut dt_exec, mut sq_exec) = (Vec::new(), Vec::new());
            {
                let mut s: *mut c_void = std::ptr::null_mut();
                assert_eq!((dt.prepare)(dt_db, dt_sql.as_ptr(), &mut s), DT_OK);
                let mut ss: *mut c_void = std::ptr::null_mut();
                assert_eq!((sq.prepare_v2)(sq_db, sq_sql.as_ptr(), -1, &mut ss, std::ptr::null_mut()), SQLITE_OK);

                for _ in 0..REPS {
                    let t0 = Instant::now();
                    for &k in &keys {
                        (dt.bind_int64)(s, 1, k);
                        assert_eq!((dt.step)(s), DT_ROW);
                        (dt.reset)(s);
                    }
                    dt_exec.push(t0.elapsed().as_secs_f64() * 1000.0);

                    let t1 = Instant::now();
                    for &k in &keys {
                        (sq.bind_int64)(ss, 1, k);
                        assert_eq!((sq.step)(ss), SQLITE_ROW);
                        (sq.reset)(ss);
                    }
                    sq_exec.push(t1.elapsed().as_secs_f64() * 1000.0);
                }
                (dt.finalize)(s);
                (sq.finalize)(ss);
            }

            // Stage 3: Reused statement, 1,000x bind + step(ROW) + full column extraction (id, name, score) + step(DONE) + reset
            let (mut dt_full, mut sq_full) = (Vec::new(), Vec::new());
            let (mut dt_chk, mut sq_chk) = (0i64, 0i64);
            {
                let mut s: *mut c_void = std::ptr::null_mut();
                assert_eq!((dt.prepare)(dt_db, dt_sql.as_ptr(), &mut s), DT_OK);
                let mut ss: *mut c_void = std::ptr::null_mut();
                assert_eq!((sq.prepare_v2)(sq_db, sq_sql.as_ptr(), -1, &mut ss, std::ptr::null_mut()), SQLITE_OK);

                for _ in 0..REPS {
                    let mut sum_id = 0i64;
                    let mut sum_len = 0usize;
                    let mut sum_sc = 0.0f64;
                    let t0 = Instant::now();
                    for &k in &keys {
                        (dt.bind_int64)(s, 1, k);
                        assert_eq!((dt.step)(s), DT_ROW);
                        sum_id += (dt.col_int64)(s, 0);
                        let mut len = 0usize;
                        let ptr = (dt.col_text)(s, 1, &mut len);
                        let bytes = std::slice::from_raw_parts(ptr as *const u8, len);
                        sum_len += bytes.len() + (bytes[0] as usize);
                        sum_sc += (dt.col_double)(s, 2);
                        assert_eq!((dt.step)(s), DT_DONE);
                        (dt.reset)(s);
                    }
                    dt_full.push(t0.elapsed().as_secs_f64() * 1000.0);
                    dt_chk = sum_id + (sum_len as i64) + (sum_sc as i64);

                    let mut sum_id = 0i64;
                    let mut sum_len = 0usize;
                    let mut sum_sc = 0.0f64;
                    let t1 = Instant::now();
                    for &k in &keys {
                        (sq.bind_int64)(ss, 1, k);
                        assert_eq!((sq.step)(ss), SQLITE_ROW);
                        sum_id += (sq.col_int64)(ss, 0);
                        let len = (sq.col_bytes)(ss, 1) as usize;
                        let ptr = (sq.col_text)(ss, 1);
                        let bytes = std::slice::from_raw_parts(ptr, len);
                        sum_len += bytes.len() + (bytes[0] as usize);
                        sum_sc += (sq.col_double)(ss, 2);
                        assert_eq!((sq.step)(ss), SQLITE_DONE);
                        (sq.reset)(ss);
                    }
                    sq_full.push(t1.elapsed().as_secs_f64() * 1000.0);
                    sq_chk = sum_id + (sum_len as i64) + (sum_sc as i64);
                }
                (dt.finalize)(s);
                (sq.finalize)(ss);
            }
            assert_eq!(dt_chk, sq_chk, "Checksum mismatch between DovetailDB and SQLite!");

            // Stage 4: Uncached (prepare+bind+step+fetch+step+finalize) x 1,000
            let (mut dt_uncached, mut sq_uncached) = (Vec::new(), Vec::new());
            for _ in 0..REPS {
                let mut sum_id = 0i64;
                let t0 = Instant::now();
                for &k in &keys {
                    let mut s: *mut c_void = std::ptr::null_mut();
                    assert_eq!((dt.prepare)(dt_db, dt_sql.as_ptr(), &mut s), DT_OK);
                    (dt.bind_int64)(s, 1, k);
                    assert_eq!((dt.step)(s), DT_ROW);
                    sum_id += (dt.col_int64)(s, 0);
                    let mut len = 0usize;
                    let _ = (dt.col_text)(s, 1, &mut len);
                    let _ = (dt.col_double)(s, 2);
                    assert_eq!((dt.step)(s), DT_DONE);
                    (dt.finalize)(s);
                }
                dt_uncached.push(t0.elapsed().as_secs_f64() * 1000.0);

                let mut sum_id2 = 0i64;
                let t1 = Instant::now();
                for &k in &keys {
                    let mut ss: *mut c_void = std::ptr::null_mut();
                    assert_eq!((sq.prepare_v2)(sq_db, sq_sql.as_ptr(), -1, &mut ss, std::ptr::null_mut()), SQLITE_OK);
                    (sq.bind_int64)(ss, 1, k);
                    assert_eq!((sq.step)(ss), SQLITE_ROW);
                    sum_id2 += (sq.col_int64)(ss, 0);
                    let _ = (sq.col_bytes)(ss, 1);
                    let _ = (sq.col_text)(ss, 1);
                    let _ = (sq.col_double)(ss, 2);
                    assert_eq!((sq.step)(ss), SQLITE_DONE);
                    (sq.finalize)(ss);
                }
                sq_uncached.push(t1.elapsed().as_secs_f64() * 1000.0);
                assert_eq!(sum_id, sum_id2);
            }

            let dp = median(&mut dt_prep);
            let sp = median(&mut sq_prep);
            let de = median(&mut dt_exec);
            let se = median(&mut sq_exec);
            let df = median(&mut dt_full);
            let sf = median(&mut sq_full);
            let du = median(&mut dt_uncached);
            let su = median(&mut sq_uncached);
            let d_fetch = (df - de).max(0.0);
            let s_fetch = (sf - se).max(0.0);

            println!("\nStage (1,000 ops, median of {} reps)            | DovetailDB C-ABI | SQLite C-ABI | Ratio (SQL/DT)", REPS);
            println!("------------------------------------------------+------------------+--------------+---------------");
            println!("1. Prepare + Finalize ONLY (1,000x)             | {:13.3} ms | {:9.3} ms | {:12.2}x", dp, sp, sp / dp);
            println!("2. Reused Stmt: Bind + Step(ROW) + Reset ONLY   | {:13.3} ms | {:9.3} ms | {:12.2}x", de, se, se / de);
            println!("3. Reused Stmt: Bind + Step + Full Fetch + Done | {:13.3} ms | {:9.3} ms | {:12.2}x", df, sf, sf / df);
            println!("   -> Derived Result Fetch + Done delta (3 - 2) | {:13.3} ms | {:9.3} ms | {:12.2}x", d_fetch, s_fetch, if d_fetch > 0.0001 { s_fetch / d_fetch } else { 0.0 });
            println!("4. Uncached: Prepare+Bind+Step+Fetch+Finalize   | {:13.3} ms | {:9.3} ms | {:12.2}x", du, su, su / du);
            println!("Verified identical output checksum: {}", dt_chk);

            (dt.close)(dt_db);
            (sq.close)(sq_db);
        }

        cleanup(&dt_path);
        cleanup(&sq_path);
    }
}
