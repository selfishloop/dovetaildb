// Stage-by-stage profiler for the 3 Codex audit performance targets (Windows x64):
//   1. 10K Prepared SQL PK Point-Reads (Direct PK vs Prepared SQL vs SQLite 3.49.1)
//   2. Single-Transaction 10K SQL INSERTs (Encode vs Storage/Txn loop vs Commit vs SQLite 3.49.1)
//   3. 50K FTS Index Build (Table scan vs Tokenize+Encode vs BTree Insert vs Persist/Flush vs SQLite FTS5)

#[cfg(not(windows))]
fn main() {
    eprintln!("bench_profile_3targets currently targets Windows x64 DLL loading.");
}

#[cfg(windows)]
fn main() {
    win::run();
}

#[cfg(windows)]
mod win {
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::sync::Arc;
    use std::time::Instant;

    use dovetail_common::{ColumnDef, DataType, Value};
    use dovetail_db::fts::FtsStreamBuilder;
    use dovetail_db::{Connection, Database, DatabaseOptions};
    use dovetail_storage::{encode_row, BTree, BufferPool, Pager, RowView};
    use dovetail_wal::SyncMode;

    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_STATIC: isize = 0;
    const SQLITE_TRANSIENT: isize = -1;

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

    #[derive(Clone, Copy)]
    struct SqliteApi {
        initialize: unsafe extern "C" fn() -> c_int,
        libversion: unsafe extern "C" fn() -> *const c_char,
        open: unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> c_int,
        close: unsafe extern "C" fn(*mut c_void) -> c_int,
        exec: unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void, *mut c_void, *mut *mut c_char) -> c_int,
        prepare_v2: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut *mut c_void, *mut *const c_char) -> c_int,
        bind_int64: unsafe extern "C" fn(*mut c_void, c_int, i64) -> c_int,
        bind_text: unsafe extern "C" fn(*mut c_void, c_int, *const c_char, c_int, isize) -> c_int,
        step: unsafe extern "C" fn(*mut c_void) -> c_int,
        reset: unsafe extern "C" fn(*mut c_void) -> c_int,
        finalize: unsafe extern "C" fn(*mut c_void) -> c_int,
        col_int64: unsafe extern "C" fn(*mut c_void, c_int) -> i64,
        col_text: unsafe extern "C" fn(*mut c_void, c_int) -> *const u8,
        col_bytes: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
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
            bind_text: load_sym(m, "sqlite3_bind_text"),
            step: load_sym(m, "sqlite3_step"),
            reset: load_sym(m, "sqlite3_reset"),
            finalize: load_sym(m, "sqlite3_finalize"),
            col_int64: load_sym(m, "sqlite3_column_int64"),
            col_text: load_sym(m, "sqlite3_column_text"),
            col_bytes: load_sym(m, "sqlite3_column_bytes"),
        };
        assert_eq!((api.initialize)(), SQLITE_OK);
        api
    }

    unsafe fn sq_exec(sq: &SqliteApi, db: *mut c_void, sql: &str) {
        let cs = CString::new(sql).unwrap();
        assert_eq!(
            (sq.exec)(db, cs.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()),
            SQLITE_OK,
            "SQLite exec failed: {}",
            sql
        );
    }

    fn cleanup(p: &str) {
        for ext in ["", ".dtwal", ".lock", ".dtdwb", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", p, ext));
        }
    }

    fn median3(mut a: [f64; 3]) -> f64 {
        a.sort_by(|x, y| x.partial_cmp(y).unwrap());
        a[1]
    }

    fn build_fts_corpus(n: usize) -> Vec<(i64, String)> {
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
            docs.push((
                id,
                format!("article {} region {} {} {} version {}", id, city, base, extra, i % 17),
            ));
        }
        docs
    }

    pub fn run() {
        let sq = unsafe { load_sqlite() };
        let sq_ver = unsafe { CStr::from_ptr((sq.libversion)()).to_string_lossy().into_owned() };
        println!("=============================================================================");
        println!("  3-Target Stage-by-Stage Profiler (Windows x64 | SQLite {} | Release)", sq_ver);
        println!("=============================================================================\n");

        profile_target1_pk_reads(&sq);
        profile_target2_single_txn_10k_insert(&sq);
        profile_target3_fts_build(&sq);
    }

    // -------------------------------------------------------------------------
    // TARGET 1: 10K Prepared SQL PK Point-Reads
    // -------------------------------------------------------------------------
    fn profile_target1_pk_reads(sq: &SqliteApi) {
        println!("--- TARGET 1: 10,000 Prepared SQL PK Reads (100K-row table, 3 rounds) ---");
        const N_ROWS: i64 = 100_000;
        const N_READS: usize = 10_000;

        let mut keys = Vec::with_capacity(N_READS);
        let mut x: u64 = 0x517CC1B727220A95;
        for _ in 0..N_READS {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            keys.push((x % (N_ROWS as u64)) as i64);
        }

        let dt_path = std::env::temp_dir().join("prof_t1_dt.dtdb").to_string_lossy().into_owned();
        let sq_path = std::env::temp_dir().join("prof_t1_sq.sqlite").to_string_lossy().into_owned();
        cleanup(&dt_path);
        cleanup(&sq_path);

        let db = Arc::new(
            Database::open(
                &dt_path,
                DatabaseOptions {
                    buffer_pool_pages: 4096,
                    sync_mode: SyncMode::Normal,
                    wal_prealloc_bytes: 32 * 1024 * 1024,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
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
        let mut batch = Vec::with_capacity(N_ROWS as usize);
        for i in 0..N_ROWS {
            batch.push((
                i,
                vec![
                    Value::Int64(i),
                    Value::Int64(i * 7),
                    Value::Int64((i % 500) + 1),
                    Value::Text("ACTIVE".into()),
                    Value::Text("Short bio payload for OLTP PK read benchmark".into()),
                ],
            ));
        }
        db.insert_batch_i64(tid, &batch).unwrap();

        let sq_cpath = CString::new(sq_path.clone()).unwrap();
        let mut sq_db: *mut c_void = std::ptr::null_mut();
        unsafe {
            assert_eq!((sq.open)(sq_cpath.as_ptr(), &mut sq_db), SQLITE_OK);
            sq_exec(sq, sq_db, "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-65536;");
            sq_exec(sq, sq_db, "CREATE TABLE bench (id INTEGER PRIMARY KEY, score INTEGER NOT NULL, amount INTEGER NOT NULL, status TEXT NOT NULL, bio TEXT NOT NULL);");
            sq_exec(sq, sq_db, "BEGIN IMMEDIATE;");
            let ins_s = CString::new("INSERT INTO bench VALUES (?1, ?2, ?3, ?4, ?5)").unwrap();
            let mut st: *mut c_void = std::ptr::null_mut();
            assert_eq!((sq.prepare_v2)(sq_db, ins_s.as_ptr(), -1, &mut st, std::ptr::null_mut()), SQLITE_OK);
            let st_txt = CString::new("ACTIVE").unwrap();
            let bio_txt = CString::new("Short bio payload for OLTP PK read benchmark").unwrap();
            for i in 0..N_ROWS {
                (sq.bind_int64)(st, 1, i);
                (sq.bind_int64)(st, 2, i * 7);
                (sq.bind_int64)(st, 3, (i % 500) + 1);
                (sq.bind_text)(st, 4, st_txt.as_ptr(), 6, SQLITE_STATIC);
                (sq.bind_text)(st, 5, bio_txt.as_ptr(), bio_txt.as_bytes().len() as c_int, SQLITE_STATIC);
                assert_eq!((sq.step)(st), SQLITE_DONE);
                (sq.reset)(st);
            }
            (sq.finalize)(st);
            sq_exec(sq, sq_db, "COMMIT;");
        }

        let sql_dt = "SELECT id, score, amount, status FROM bench WHERE id = $1";
        let sql_sq = CString::new("SELECT id, score, amount, status FROM bench WHERE id = ?1").unwrap();

        // Warmup
        let mut conn = Connection::new(db.clone());
        let prep = conn.prepare(sql_dt).unwrap();
        for &k in &keys {
            let _ = conn.execute_prepared(&prep, &[Value::Int64(k)]).unwrap();
        }
        let mut sq_st: *mut c_void = std::ptr::null_mut();
        unsafe {
            assert_eq!((sq.prepare_v2)(sq_db, sql_sq.as_ptr(), -1, &mut sq_st, std::ptr::null_mut()), SQLITE_OK);
            for &k in &keys {
                (sq.bind_int64)(sq_st, 1, k);
                assert_eq!((sq.step)(sq_st), SQLITE_ROW);
                (sq.reset)(sq_st);
            }
        }

        let mut dt_direct_r = [0.0; 3];
        let mut dt_sql_r = [0.0; 3];
        let mut sq_sql_r = [0.0; 3];
        let mut dt_prep1k_r = [0.0; 3];
        let mut chk_direct = 0i64;
        let mut chk_dt_sql = 0i64;
        let mut chk_sq_sql = 0i64;

        for round in 0..3 {
            // (a) Prepare 1,000x
            let t0 = Instant::now();
            for _ in 0..1000 {
                let _ = conn.prepare(sql_dt).unwrap();
            }
            dt_prep1k_r[round] = t0.elapsed().as_secs_f64() * 1000.0;

            // (b) Direct PK lookup (`db.get_row_i64` -> decodes full row Vec<Value>)
            let mut sum = 0i64;
            let t0 = Instant::now();
            for &k in &keys {
                let row = db.get_row_i64(tid, k).unwrap().unwrap();
                if let (Value::Int64(id), Value::Int64(sc), Value::Int64(am), Value::Text(st)) =
                    (&row[0], &row[1], &row[2], &row[3])
                {
                    sum += *id + *sc + *am + (st.len() as i64);
                }
            }
            dt_direct_r[round] = t0.elapsed().as_secs_f64() * 1000.0;
            chk_direct = sum;

            // (c) Prepared SQL PK read (`conn.execute_prepared` -> full QueryResult extraction)
            let mut sum = 0i64;
            let mut pbuf = [Value::Int64(0)];
            let t0 = Instant::now();
            for &k in &keys {
                pbuf[0] = Value::Int64(k);
                let res = conn.execute_prepared(&prep, &pbuf).unwrap();
                let row = &res.rows[0];
                if let (Value::Int64(id), Value::Int64(sc), Value::Int64(am), Value::Text(st)) =
                    (&row[0], &row[1], &row[2], &row[3])
                {
                    sum += *id + *sc + *am + (st.len() as i64);
                }
            }
            dt_sql_r[round] = t0.elapsed().as_secs_f64() * 1000.0;
            chk_dt_sql = sum;

            // (d) SQLite prepared PK read + full column extraction
            let mut sum = 0i64;
            let t0 = Instant::now();
            unsafe {
                for &k in &keys {
                    (sq.bind_int64)(sq_st, 1, k);
                    assert_eq!((sq.step)(sq_st), SQLITE_ROW);
                    let id = (sq.col_int64)(sq_st, 0);
                    let sc = (sq.col_int64)(sq_st, 1);
                    let am = (sq.col_int64)(sq_st, 2);
                    let len = (sq.col_bytes)(sq_st, 3) as usize;
                    let ptr = (sq.col_text)(sq_st, 3);
                    let st = std::str::from_utf8_unchecked(std::slice::from_raw_parts(ptr, len));
                    sum += id + sc + am + (st.len() as i64);
                    assert_eq!((sq.step)(sq_st), SQLITE_DONE);
                    (sq.reset)(sq_st);
                }
            }
            sq_sql_r[round] = t0.elapsed().as_secs_f64() * 1000.0;
            chk_sq_sql = sum;
        }

        assert_eq!(chk_direct, chk_dt_sql);
        assert_eq!(chk_direct, chk_sq_sql);

        let m_dir = median3(dt_direct_r);
        let m_dt = median3(dt_sql_r);
        let m_sq = median3(sq_sql_r);
        println!("  1,000x prepare (standalone)             : {:.3} ms ({:.2} us/prep)", median3(dt_prep1k_r), median3(dt_prep1k_r));
        println!("  10K Direct db.get_row_i64 (lookup+dec)  : {:.3} ms  (rounds: {:?})", m_dir, dt_direct_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  10K Prepared SQL execute_prepared       : {:.3} ms  (rounds: {:?})", m_dt, dt_sql_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  10K SQLite prepared (bind+step+fetch)   : {:.3} ms  (rounds: {:?})", m_sq, sq_sql_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  -> SQL planner/layout/proj overhead     : {:.3} ms ({:.1}% of execute_prepared!)", m_dt - m_dir, (m_dt - m_dir) / m_dt * 100.0);
        println!("  -> Ratio SQLite/Dovetail Prepared SQL   : {:.2}x (checksum={})\n", m_sq / m_dt, chk_direct);

        unsafe {
            (sq.finalize)(sq_st);
            (sq.close)(sq_db);
        }
        drop(conn);
        drop(db);
        cleanup(&dt_path);
        cleanup(&sq_path);
    }

    // -------------------------------------------------------------------------
    // TARGET 2: Single-Transaction 10,000 SQL INSERTs
    // -------------------------------------------------------------------------
    fn profile_target2_single_txn_10k_insert(sq: &SqliteApi) {
        println!("--- TARGET 2: Single-Txn 10,000 Prepared SQL INSERTs (3 rounds, WAL+NORMAL) ---");
        const N: i64 = 10_000;
        let payload = "order_event_payload";

        let mut dt_total_r = [0.0; 3];
        let mut dt_loop_r = [0.0; 3];
        let mut dt_commit_r = [0.0; 3];
        let mut dt_encode_r = [0.0; 3];
        let mut sq_total_r = [0.0; 3];
        let mut sq_loop_r = [0.0; 3];
        let mut sq_commit_r = [0.0; 3];

        for round in 0..3 {
            let dt_path = std::env::temp_dir().join(format!("prof_t2_dt_{}.dtdb", round)).to_string_lossy().into_owned();
            let sq_path = std::env::temp_dir().join(format!("prof_t2_sq_{}.sqlite", round)).to_string_lossy().into_owned();
            cleanup(&dt_path);
            cleanup(&sq_path);

            // DovetailDB
            let db = Arc::new(
                Database::open(
                    &dt_path,
                    DatabaseOptions {
                        buffer_pool_pages: 4096,
                        sync_mode: SyncMode::Normal,
                        wal_prealloc_bytes: 32 * 1024 * 1024,
                        ..Default::default()
                    },
                )
                .unwrap(),
            );
            db.execute_sql("CREATE TABLE tx_log (id BIGINT PRIMARY KEY, val BIGINT, payload TEXT);")
                .unwrap();
            let schema = db.table_schema("tx_log").unwrap();

            // Measure pure encode_row x 10,000
            let mut enc_buf = Vec::with_capacity(128);
            let mut enc_params = [Value::Int64(0), Value::Int64(0), Value::Text(payload.into())];
            let te0 = Instant::now();
            for i in 0..N {
                enc_params[0] = Value::Int64(i);
                enc_params[1] = Value::Int64(i * 10);
                encode_row(&schema, 1, 0, &enc_params, &mut enc_buf).unwrap();
            }
            dt_encode_r[round] = te0.elapsed().as_secs_f64() * 1000.0;

            let mut c = Connection::new(db.clone());
            let ins = c.prepare("INSERT INTO tx_log VALUES ($1, $2, $3)").unwrap();
            let mut row_params = [Value::Int64(0), Value::Int64(0), Value::Text(payload.into())];

            let t0 = Instant::now();
            c.begin().unwrap();
            for i in 0..N {
                row_params[0] = Value::Int64(i);
                row_params[1] = Value::Int64(i * 10);
                c.execute_prepared(&ins, &row_params).unwrap();
            }
            let t_after_loop = Instant::now();
            c.commit().unwrap();
            let t_end = Instant::now();

            dt_loop_r[round] = (t_after_loop - t0).as_secs_f64() * 1000.0;
            dt_commit_r[round] = (t_end - t_after_loop).as_secs_f64() * 1000.0;
            dt_total_r[round] = (t_end - t0).as_secs_f64() * 1000.0;

            let cnt = db.execute_sql("SELECT COUNT(*) FROM tx_log").unwrap();
            assert_eq!(cnt.rows[0][0], Value::Int64(N));
            drop(c);
            drop(db);

            // SQLite 3.49.1
            unsafe {
                let cp = CString::new(sq_path.clone()).unwrap();
                let mut sdb: *mut c_void = std::ptr::null_mut();
                assert_eq!((sq.open)(cp.as_ptr(), &mut sdb), SQLITE_OK);
                sq_exec(sq, sdb, "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-65536;");
                sq_exec(sq, sdb, "CREATE TABLE tx_log (id INTEGER PRIMARY KEY, val INTEGER, payload TEXT);");
                let ins_sql = CString::new("INSERT INTO tx_log VALUES (?1, ?2, ?3);").unwrap();
                let mut st: *mut c_void = std::ptr::null_mut();
                assert_eq!((sq.prepare_v2)(sdb, ins_sql.as_ptr(), -1, &mut st, std::ptr::null_mut()), SQLITE_OK);

                let t0 = Instant::now();
                sq_exec(sq, sdb, "BEGIN IMMEDIATE;");
                for i in 0..N {
                    (sq.bind_int64)(st, 1, i);
                    (sq.bind_int64)(st, 2, i * 10);
                    (sq.bind_text)(st, 3, payload.as_ptr() as *const c_char, payload.len() as c_int, SQLITE_STATIC);
                    assert_eq!((sq.step)(st), SQLITE_DONE);
                    (sq.reset)(st);
                }
                let t_after_loop = Instant::now();
                sq_exec(sq, sdb, "COMMIT;");
                let t_end = Instant::now();

                sq_loop_r[round] = (t_after_loop - t0).as_secs_f64() * 1000.0;
                sq_commit_r[round] = (t_end - t_after_loop).as_secs_f64() * 1000.0;
                sq_total_r[round] = (t_end - t0).as_secs_f64() * 1000.0;
                (sq.finalize)(st);
                (sq.close)(sdb);
            }

            cleanup(&dt_path);
            cleanup(&sq_path);
        }

        println!("  DovetailDB pure encode_row (10K)        : {:.3} ms", median3(dt_encode_r));
        println!("  DovetailDB BEGIN + 10K execute_prepared : {:.3} ms  (rounds: {:?})", median3(dt_loop_r), dt_loop_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  DovetailDB COMMIT (WAL batch + unlock)  : {:.3} ms  (rounds: {:?})", median3(dt_commit_r), dt_commit_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  DovetailDB TOTAL                        : {:.3} ms", median3(dt_total_r));
        println!("  SQLite BEGIN + 10K bind+step+reset      : {:.3} ms  (rounds: {:?})", median3(sq_loop_r), sq_loop_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  SQLite COMMIT                           : {:.3} ms  (rounds: {:?})", median3(sq_commit_r), sq_commit_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  SQLite TOTAL                            : {:.3} ms", median3(sq_total_r));
        println!("  -> Ratio SQLite/Dovetail TOTAL          : {:.2}x\n", median3(sq_total_r) / median3(dt_total_r));
    }

    // -------------------------------------------------------------------------
    // TARGET 3: 50,000-doc FTS Index Build Breakdown on Windows x64
    // -------------------------------------------------------------------------
    fn profile_target3_fts_build(sq: &SqliteApi) {
        println!("--- TARGET 3: 50,000-doc FTS Index Build Breakdown (Windows x64, 3 rounds) ---");
        let docs = build_fts_corpus(50_000);

        let mut tok_only_r = [0.0; 3];
        let mut btree_ins_r = [0.0; 3];
        let mut full_create_r = [0.0; 3];
        let mut sq_fts5_r = [0.0; 3];

        for round in 0..3 {
            // (a) Pure tokenization + varint posting stream building (CPU + RAM)
            let t0 = Instant::now();
            let mut builder = FtsStreamBuilder::new();
            for (pk, body) in &docs {
                builder.add_doc_sorted(*pk, body);
            }
            let t_tok = Instant::now();
            tok_only_r[round] = (t_tok - t0).as_secs_f64() * 1000.0;

            // (b) Pure BTree finish_fresh (sort terms + insert_batch into empty BTree, NO disk flush)
            let scratch_p = std::env::temp_dir().join(format!("prof_t3_tree_{}.dtdb", round)).to_string_lossy().into_owned();
            cleanup(&scratch_p);
            let pager = Arc::new(Pager::open(&scratch_p).unwrap());
            let pool = Arc::new(BufferPool::new(pager, 4096));
            let tree = BTree::create(pool.clone()).unwrap();
            let t_ins0 = Instant::now();
            builder.finish_fresh(&tree, 1).unwrap();
            btree_ins_r[round] = t_ins0.elapsed().as_secs_f64() * 1000.0;
            drop(tree);
            drop(pool);
            cleanup(&scratch_p);

            // (c) Full `db.create_fts_index` (includes table scan + tokenize + BTree write + persist_index_entry flush_all!)
            let dt_path = std::env::temp_dir().join(format!("prof_t3_dt_{}.dtdb", round)).to_string_lossy().into_owned();
            cleanup(&dt_path);
            let db = Database::open(
                &dt_path,
                DatabaseOptions {
                    buffer_pool_pages: 4096,
                    sync_mode: SyncMode::Normal,
                    wal_prealloc_bytes: 32 * 1024 * 1024,
                    wal_checkpoint_threshold_bytes: 0,
                    ..Default::default()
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

            let t_c0 = Instant::now();
            db.create_fts_index(tid, "idx_articles_fts", 1).unwrap();
            full_create_r[round] = t_c0.elapsed().as_secs_f64() * 1000.0;
            drop(db);
            cleanup(&dt_path);

            // (d) SQLite 3.49.1 FTS5 build on identical 50,000 docs
            let sq_path = std::env::temp_dir().join(format!("prof_t3_sq_{}.sqlite", round)).to_string_lossy().into_owned();
            cleanup(&sq_path);
            unsafe {
                let cp = CString::new(sq_path.clone()).unwrap();
                let mut sdb: *mut c_void = std::ptr::null_mut();
                assert_eq!((sq.open)(cp.as_ptr(), &mut sdb), SQLITE_OK);
                sq_exec(sq, sdb, "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-65536;");
                sq_exec(sq, sdb, "CREATE TABLE articles (id INTEGER PRIMARY KEY, body TEXT NOT NULL);");
                sq_exec(sq, sdb, "BEGIN IMMEDIATE;");
                let ins_s = CString::new("INSERT INTO articles VALUES (?1, ?2)").unwrap();
                let mut st: *mut c_void = std::ptr::null_mut();
                assert_eq!((sq.prepare_v2)(sdb, ins_s.as_ptr(), -1, &mut st, std::ptr::null_mut()), SQLITE_OK);
                for (id, body) in &docs {
                    (sq.bind_int64)(st, 1, *id);
                    (sq.bind_text)(st, 2, body.as_ptr() as *const c_char, body.len() as c_int, SQLITE_TRANSIENT);
                    assert_eq!((sq.step)(st), SQLITE_DONE);
                    (sq.reset)(st);
                }
                (sq.finalize)(st);
                sq_exec(sq, sdb, "COMMIT;");

                let t_s0 = Instant::now();
                sq_exec(sq, sdb, "CREATE VIRTUAL TABLE articles_fts USING fts5(body, content='articles', content_rowid='id');");
                sq_exec(sq, sdb, "INSERT INTO articles_fts(articles_fts) VALUES('rebuild');");
                sq_fts5_r[round] = t_s0.elapsed().as_secs_f64() * 1000.0;
                (sq.close)(sdb);
            }
            cleanup(&sq_path);
        }

        let m_tok = median3(tok_only_r);
        let m_bt = median3(btree_ins_r);
        let m_full = median3(full_create_r);
        let m_sq = median3(sq_fts5_r);
        let m_scan_and_persist = (m_full - m_tok - m_bt).max(0.0);

        println!("  1. Tokenize + FtsStreamBuilder::add_doc : {:.2} ms  (rounds: {:?})", m_tok, tok_only_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  2. Sort terms + BTree::insert_batch     : {:.2} ms  (rounds: {:?})", m_bt, btree_ins_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  3. Remaining (table scan + flush_all!)  : {:.2} ms  (full - tok - btree)", m_scan_and_persist);
        println!("  4. Full db.create_fts_index TOTAL       : {:.2} ms  (rounds: {:?})", m_full, full_create_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  5. SQLite FTS5 rebuild TOTAL            : {:.2} ms  (rounds: {:?})", m_sq, sq_fts5_r.map(|v| (v * 100.0).round() / 100.0));
        println!("  -> Ratio SQLite/Dovetail FTS Build      : {:.2}x", m_sq / m_full);

        // Touch RowView import to avoid unused warning
        let _ = std::mem::size_of::<RowView<'_>>();
    }
}
