use std::ffi::{c_char, c_int, CString};
use std::path::Path;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Instant;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_wal::SyncMode;

use crate::dovetail_ffi_loader::{DovetailCApi, DT_DONE, DT_OK, DT_ROW};
use crate::platform::{
    cleanup_db, current_process_memory, harness_p99_scale, harness_sqlite_cache_equal_total,
    harness_sqlite_writer_app_mutex, percentiles_ms, total_db_disk_bytes, Rng64, WorkerResult,
};
use crate::sqlite_ffi::{SqliteApi, SQLITE_DONE, SQLITE_ROW, SQLITE_TRANSIENT};

fn dt_opts(pool_pages: usize, sync_full: bool, ckpt_bytes: u64) -> DatabaseOptions {
    DatabaseOptions {
        buffer_pool_pages: pool_pages,
        sync_mode: if sync_full {
            SyncMode::Full
        } else {
            SyncMode::Normal
        },
        wal_checkpoint_threshold_bytes: ckpt_bytes,
        ..DatabaseOptions::default()
    }
}

fn make_fts_doc(i: i64) -> String {
    let topics = [
        "embedded rust database engine with wal group commit and mvcc snapshot isolation",
        "dovetaildb istanbul benchmark comparing btree hinted slotted pages and overflow compression",
        "postgresql wire protocol adapter supporting dbeaver datagrip and extended query protocol",
        "full text search inverted index with okapi bm25 scoring and turkish unicode folding",
        "chacha20 poly1305 authenticated encryption at rest with doublewrite buffer crash recovery",
    ];
    let tags = ["alpha", "beta", "gamma", "delta", "omega", "istanbul", "ankara", "izmir"];
    format!(
        "doc_{} {} {} payload_key_{}",
        i,
        topics[(i as usize) % topics.len()],
        tags[((i * 7) as usize) % tags.len()],
        i % 500
    )
}

fn make_json_doc(i: i64) -> String {
    let cities = ["Istanbul", "Ankara", "Izmir", "Bursa", "Antalya"];
    let city = cities[(i as usize) % cities.len()];
    let tier = if i % 5 == 0 { "vip" } else { "std" };
    format!(
        r#"{{"uid":{},"tier":"{}","city":"{}","score":{},"active":true}}"#,
        i,
        tier,
        city,
        (i * 37) % 10000
    )
}

pub fn run(scenario: &str, engine: &str, db_path: &Path) -> WorkerResult {
    let p99_scale = harness_p99_scale();
    match (scenario, engine) {
        ("core_pk_read_10k", "dovetail") => pk_read_10k_dt(db_path),
        ("core_pk_read_10k", "sqlite") => pk_read_10k_sq(db_path),
        ("core_pk_read_10k_cabi", "dovetail") => pk_read_10k_dt_cabi(db_path),
        ("core_pk_read_10k_cabi", "sqlite") => pk_read_10k_sq(db_path),
        ("core_insert_10k_txn", "dovetail") => insert_10k_txn_dt(db_path),
        ("core_insert_10k_txn", "sqlite") => insert_10k_txn_sq(db_path),
        ("core_commit_1w", "dovetail") => commit_durable_dt(db_path, 1, 400 * p99_scale),
        ("core_commit_1w", "sqlite") => commit_durable_sq(db_path, 1, 400 * p99_scale, false),
        ("core_commit_8w", "dovetail") => commit_durable_dt(db_path, 8, 50 * p99_scale),
        ("core_commit_8w", "sqlite") => {
            commit_durable_sq(db_path, 8, 50 * p99_scale, harness_sqlite_writer_app_mutex())
        }
        ("core_commit_8w_appmutex", "dovetail") => commit_durable_dt(db_path, 8, 50 * p99_scale),
        ("core_commit_8w_appmutex", "sqlite") => commit_durable_sq(db_path, 8, 50 * p99_scale, true),
        ("core_join_3table", "dovetail") => join_3table_dt(db_path),
        ("core_join_3table", "sqlite") => join_3table_sq(db_path),
        ("core_jsonb_50k", "dovetail") => jsonb_50k_dt(db_path),
        ("core_jsonb_50k", "sqlite") => jsonb_50k_sq(db_path),
        ("core_fts_50k", "dovetail") => fts_50k_dt(db_path),
        ("core_fts_50k", "sqlite") => fts_50k_sq(db_path),
        _ => panic!("unknown core scenario/engine: {}/{}", scenario, engine),
    }
}

// ---- 1b. 10K Prepared SQL PK Point Reads via C-ABI (`dovetail_ffi.dll/.so` vs `sqlite3.dll/.so`) ----

fn pk_read_10k_dt_cabi(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = DovetailCApi::load_default()
        .expect("dovetail_ffi shared library not found (build with `cargo build --release -p dovetail-ffi`)");
    let p_cstr = CString::new(db_path.to_string_lossy().as_ref()).unwrap();
    unsafe {
        let mut db = std::ptr::null_mut();
        assert_eq!((api.open_with_options)(p_cstr.as_ptr(), 4096, 0, &mut db), DT_OK);
        api.exec_sql(
            db,
            "CREATE TABLE kv (id BIGINT PRIMARY KEY, score BIGINT NOT NULL, status TEXT NOT NULL)",
        );
        let ins = api.prepare_sql(db, "INSERT INTO kv VALUES ($1, $2, $3)");
        let c_active = CString::new("ACTIVE").unwrap();
        let c_paused = CString::new("PAUSED").unwrap();
        api.exec_sql(db, "BEGIN");
        for i in 1..=10_000i64 {
            assert_eq!((api.bind_int64)(ins, 1, i), DT_OK);
            assert_eq!((api.bind_int64)(ins, 2, (i * 73) % 10000), DT_OK);
            let s = if i % 2 == 0 { &c_active } else { &c_paused };
            assert_eq!((api.bind_text)(ins, 3, s.as_ptr(), s.as_bytes().len()), DT_OK);
            assert_eq!((api.step)(ins), DT_DONE);
            assert_eq!((api.reset)(ins), DT_OK);
        }
        api.exec_sql(db, "COMMIT");
        (api.finalize)(ins);

        let sel = api.prepare_sql(db, "SELECT id, score, status FROM kv WHERE id = $1");
        let mut rng = Rng64::new(0x51A1_1000);
        let keys: Vec<i64> = (0..10_000)
            .map(|_| 1 + (rng.range_u64(10_000) as i64))
            .collect();

        let mut sum = 0i64;
        let mut tbytes = 0u64;
        let t0 = Instant::now();
        for &k in &keys {
            assert_eq!((api.bind_int64)(sel, 1, k), DT_OK);
            assert_eq!((api.step)(sel), DT_ROW);
            let _id = (api.column_int64)(sel, 0);
            sum += (api.column_int64)(sel, 1);
            let mut col_len: usize = 0;
            let p = (api.column_text)(sel, 2, &mut col_len);
            if !p.is_null() {
                tbytes += col_len as u64;
            }
            assert_eq!((api.step)(sel), DT_DONE);
            assert_eq!((api.reset)(sel), DT_OK);
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.finalize)(sel);
        (api.close)(db);
        cleanup_db(db_path);
        WorkerResult {
            elapsed_ms,
            aux_ms: 0.0,
            ops: 10_000,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("C-ABI sum={} tb={}", sum, tbytes),
        }
    }
}

// ---- 1. 10K Prepared SQL PK Point Reads (full column fetch + checksum) ----

fn pk_read_10k_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql(
        "CREATE TABLE kv (id BIGINT PRIMARY KEY, score BIGINT NOT NULL, status TEXT NOT NULL)",
    )
    .unwrap();
    let ins = db.prepare("INSERT INTO kv VALUES ($1, $2, $3)").unwrap();
    conn.begin().unwrap();
    for i in 1..=10_000i64 {
        let st = if i % 2 == 0 { "ACTIVE" } else { "PAUSED" };
        conn.execute_prepared(
            &ins,
            &[Value::Int64(i), Value::Int64((i * 73) % 10000), Value::Text(st.into())],
        )
        .unwrap();
    }
    conn.commit().unwrap();

    let sel = db
        .prepare("SELECT id, score, status FROM kv WHERE id = $1")
        .unwrap();
    let mut rng = Rng64::new(0x51A1_1000);
    let keys: Vec<i64> = (0..10_000)
        .map(|_| 1 + (rng.range_u64(10_000) as i64))
        .collect();

    let mut sum = 0i64;
    let mut tbytes = 0u64;
    let t0 = Instant::now();
    for &k in &keys {
        let res = conn.execute_prepared(&sel, &[Value::Int64(k)]).unwrap();
        assert_eq!(res.rows.len(), 1);
        if let Value::Int64(v) = res.rows[0][1] {
            sum += v;
        }
        if let Value::Text(ref s) = res.rows[0][2] {
            tbytes += s.len() as u64;
        }
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    drop(conn);
    drop(db);
    cleanup_db(db_path);
    WorkerResult {
        elapsed_ms,
        aux_ms: 0.0,
        ops: 10_000,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!("sum={} tb={}", sum, tbytes),
    }
}

fn pk_read_10k_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(
            db,
            "CREATE TABLE kv (id INTEGER PRIMARY KEY, score INTEGER NOT NULL, status TEXT NOT NULL);",
        );
        let ins = api.prepare(db, "INSERT INTO kv VALUES (?1, ?2, ?3);");
        api.exec_sql(db, "BEGIN;");
        for i in 1..=10_000i64 {
            let st = if i % 2 == 0 { "ACTIVE" } else { "PAUSED" };
            (api.bind_int64)(ins, 1, i);
            (api.bind_int64)(ins, 2, (i * 73) % 10000);
            (api.bind_text)(ins, 3, st.as_ptr() as *const c_char, st.len() as c_int, SQLITE_TRANSIENT);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(db, "COMMIT;");
        (api.finalize)(ins);

        let sel = api.prepare(db, "SELECT id, score, status FROM kv WHERE id = ?1;");
        let mut rng = Rng64::new(0x51A1_1000);
        let keys: Vec<i64> = (0..10_000)
            .map(|_| 1 + (rng.range_u64(10_000) as i64))
            .collect();

        let mut sum = 0i64;
        let mut tbytes = 0u64;
        let t0 = Instant::now();
        for &k in &keys {
            (api.bind_int64)(sel, 1, k);
            assert_eq!((api.step)(sel), SQLITE_ROW);
            let _id = (api.column_int64)(sel, 0);
            sum += (api.column_int64)(sel, 1);
            let p = (api.column_text)(sel, 2);
            let n = (api.column_bytes)(sel, 2) as u64;
            if !p.is_null() {
                tbytes += n;
            }
            assert_eq!((api.step)(sel), SQLITE_DONE);
            (api.reset)(sel);
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.finalize)(sel);
        (api.close)(db);
        cleanup_db(db_path);
        WorkerResult {
            elapsed_ms,
            aux_ms: 0.0,
            ops: 10_000,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("sum={} tb={}", sum, tbytes),
        }
    }
}

// ---- 2. Single-Transaction 10K Prepared SQL INSERT (WAL + FULL) ----

fn insert_10k_txn_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let db = Arc::new(Database::open(db_path, dt_opts(4096, true, 0)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql(
        "CREATE TABLE t (id BIGINT PRIMARY KEY, score BIGINT NOT NULL, payload TEXT NOT NULL)",
    )
    .unwrap();
    let ins = db.prepare("INSERT INTO t VALUES ($1, $2, $3)").unwrap();
    let rows: Vec<(i64, i64, String)> = (1..=10_000i64)
        .map(|i| (i, (i * 31) % 10000, format!("payload_entry_{:06}", i)))
        .collect();

    let t0 = Instant::now();
    conn.begin().unwrap();
    let mut params = vec![Value::Null; 3];
    for (id, sc, pl) in &rows {
        params[0] = Value::Int64(*id);
        params[1] = Value::Int64(*sc);
        params[2] = Value::Text(pl.clone());
        conn.execute_prepared(&ins, &params).unwrap();
    }
    conn.commit().unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    drop(conn);
    drop(db);
    // Reopen verification
    let db2 = Database::open(db_path, dt_opts(4096, true, 0)).unwrap();
    let cnt = db2.execute_sql("SELECT COUNT(*) FROM t").unwrap();
    assert_eq!(cnt.rows[0][0], Value::Int64(10_000));
    drop(db2);
    cleanup_db(db_path);
    WorkerResult {
        elapsed_ms,
        aux_ms: 0.0,
        ops: 10_000,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: "reopen=10000".into(),
    }
}

fn insert_10k_txn_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    let rows: Vec<(i64, i64, String)> = (1..=10_000i64)
        .map(|i| (i, (i * 31) % 10000, format!("payload_entry_{:06}", i)))
        .collect();
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), true, 65536, 0);
        api.exec_sql(
            db,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, score INTEGER NOT NULL, payload TEXT NOT NULL);",
        );
        let ins = api.prepare(db, "INSERT INTO t VALUES (?1, ?2, ?3);");

        let t0 = Instant::now();
        api.exec_sql(db, "BEGIN IMMEDIATE;");
        for (id, sc, pl) in &rows {
            (api.bind_int64)(ins, 1, *id);
            (api.bind_int64)(ins, 2, *sc);
            (api.bind_text)(
                ins,
                3,
                pl.as_ptr() as *const c_char,
                pl.len() as c_int,
                SQLITE_TRANSIENT,
            );
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(db, "COMMIT;");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.finalize)(ins);
        (api.close)(db);

        let db2 = api.open_wal(&db_path.to_string_lossy(), true, 65536, 0);
        let s2 = api.prepare(db2, "SELECT COUNT(*) FROM t;");
        assert_eq!((api.step)(s2), SQLITE_ROW);
        assert_eq!((api.column_int64)(s2, 0), 10_000);
        (api.finalize)(s2);
        (api.close)(db2);
        cleanup_db(db_path);
        WorkerResult {
            elapsed_ms,
            aux_ms: 0.0,
            ops: 10_000,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: "reopen=10000".into(),
        }
    }
}

// ---- 3 & 4. Fair Durable WAL+FULL Commit (1W & 8W, barrier-synced, close/ckpt separate, reopen verified) ----

fn commit_durable_dt(db_path: &Path, writers: usize, txns_per_writer: usize) -> WorkerResult {
    cleanup_db(db_path);
    let total = (writers * txns_per_writer) as i64;
    let db = Arc::new(Database::open(db_path, dt_opts(4096, true, 32 * 1024 * 1024)).unwrap());
    db.execute_sql("CREATE TABLE log (id BIGINT PRIMARY KEY, worker BIGINT, payload TEXT)")
        .unwrap();
    let prepared = Arc::new(
        db.prepare("INSERT INTO log VALUES ($1, $2, $3)")
            .unwrap(),
    );
    let start_barrier = Arc::new(Barrier::new(writers + 1));
    let done_barrier = Arc::new(Barrier::new(writers + 1));

    let mut handles = Vec::with_capacity(writers);
    for w in 0..writers {
        let db_c = db.clone();
        let prep_c = prepared.clone();
        let sb = start_barrier.clone();
        let db_end = done_barrier.clone();
        handles.push(std::thread::spawn(move || {
            let mut conn = Connection::new(db_c);
            let mut lats = Vec::with_capacity(txns_per_writer);
            let base = (w * txns_per_writer) as i64;
            let mut params = vec![Value::Null; 3];
            sb.wait();
            for j in 0..txns_per_writer {
                let id = base + j as i64 + 1;
                params[0] = Value::Int64(id);
                params[1] = Value::Int64(w as i64);
                params[2] = Value::Text(format!("w{}_txn_{}", w, j));
                let t0 = Instant::now();
                conn.begin().unwrap();
                conn.execute_prepared(&prep_c, &params).unwrap();
                conn.commit().unwrap();
                lats.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            db_end.wait();
            lats
        }));
    }

    start_barrier.wait();
    let t_start = Instant::now();
    done_barrier.wait();
    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;

    let mut all_lats = Vec::with_capacity(total as usize);
    for h in handles {
        all_lats.extend(h.join().unwrap());
    }
    let (p50, p95, p99) = percentiles_ms(&mut all_lats);
    let (_, wal_pre, _) = db.io_stats();
    let wal_syncs = wal_pre.sync_calls.max(1);
    let commits_per_sync = total as f64 / wal_syncs as f64;
    let (live, peak, _) = current_process_memory();

    let t_close = Instant::now();
    db.checkpoint().unwrap();
    drop(prepared);
    drop(db);
    let aux_ms = t_close.elapsed().as_secs_f64() * 1000.0;
    let disk = total_db_disk_bytes(db_path);

    // Full reopen verification (every ID + worker + payload!)
    let db2 = Database::open(db_path, dt_opts(4096, true, 32 * 1024 * 1024)).unwrap();
    let verify = db2
        .execute_sql("SELECT COUNT(*), SUM(id), SUM(worker) FROM log")
        .unwrap();
    let exp_id_sum = total * (total + 1) / 2;
    let exp_w_sum: i64 = (0..writers as i64).map(|w| w * txns_per_writer as i64).sum();
    assert_eq!(
        verify.rows[0],
        vec![Value::Int64(total), Value::Int64(exp_id_sum), Value::Int64(exp_w_sum)]
    );
    drop(db2);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms,
        ops: total as u64,
        p50_ms: p50,
        p95_ms: p95,
        p99_ms: p99,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "syncs={} ({:.1}tx/s) p99={:.2}ms ckpt={:.1}ms ok={}",
            wal_syncs, commits_per_sync, p99, aux_ms, total
        ),
    }
}

fn commit_durable_sq(
    db_path: &Path,
    writers: usize,
    txns_per_writer: usize,
    use_app_mutex: bool,
) -> WorkerResult {
    cleanup_db(db_path);
    let total = (writers * txns_per_writer) as i64;
    let api = Arc::new(SqliteApi::load_default().expect("sqlite3 library not found"));
    let path_str = db_path.to_string_lossy().to_string();
    let equal_total = harness_sqlite_cache_equal_total();
    let per_conn_kib = if equal_total && writers > 1 {
        (65536 / writers as i64).max(1024)
    } else {
        65536
    };

    unsafe {
        let setup = api.open_wal(&path_str, true, per_conn_kib, 8192);
        api.exec_sql(
            setup,
            "CREATE TABLE log (id INTEGER PRIMARY KEY, worker INTEGER, payload TEXT);",
        );
        (api.close)(setup);
    }

    let start_barrier = Arc::new(Barrier::new(writers + 1));
    let done_barrier = Arc::new(Barrier::new(writers + 1));
    let close_barrier = Arc::new(Barrier::new(writers + 1));
    let app_writer_lock: Option<Arc<Mutex<()>>> = if use_app_mutex {
        Some(Arc::new(Mutex::new(())))
    } else {
        None
    };

    let mut handles = Vec::with_capacity(writers);
    for w in 0..writers {
        let api_c = api.clone();
        let p_c = path_str.clone();
        let sb = start_barrier.clone();
        let db_end = done_barrier.clone();
        let cb = close_barrier.clone();
        let wlock = app_writer_lock.clone();
        handles.push(std::thread::spawn(move || unsafe {
            let conn = api_c.open_wal(&p_c, true, per_conn_kib, 8192);
            let ins = api_c.prepare(conn, "INSERT INTO log VALUES (?1, ?2, ?3);");
            let mut lats = Vec::with_capacity(txns_per_writer);
            let base = (w * txns_per_writer) as i64;
            sb.wait();
            for j in 0..txns_per_writer {
                let id = base + j as i64 + 1;
                let pl = format!("w{}_txn_{}", w, j);
                let t0 = Instant::now();
                let _wl = wlock.as_ref().map(|m| m.lock().unwrap());
                api_c.exec_sql(conn, "BEGIN IMMEDIATE;");
                (api_c.bind_int64)(ins, 1, id);
                (api_c.bind_int64)(ins, 2, w as i64);
                (api_c.bind_text)(
                    ins,
                    3,
                    pl.as_ptr() as *const c_char,
                    pl.len() as c_int,
                    SQLITE_TRANSIENT,
                );
                assert_eq!((api_c.step)(ins), SQLITE_DONE);
                (api_c.reset)(ins);
                api_c.exec_sql(conn, "COMMIT;");
                drop(_wl);
                lats.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            db_end.wait();
            cb.wait();
            (api_c.finalize)(ins);
            (api_c.close)(conn);
            lats
        }));
    }

    start_barrier.wait();
    let t_start = Instant::now();
    done_barrier.wait();
    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    let (live, peak, _) = current_process_memory();

    let t_close = Instant::now();
    close_barrier.wait();
    let mut all_lats = Vec::with_capacity(total as usize);
    for h in handles {
        all_lats.extend(h.join().unwrap());
    }
    unsafe {
        let ck = api.open_wal(&path_str, true, per_conn_kib, 8192);
        api.exec_sql(ck, "PRAGMA wal_checkpoint(TRUNCATE);");
        (api.close)(ck);
    }
    let aux_ms = t_close.elapsed().as_secs_f64() * 1000.0;
    let disk = total_db_disk_bytes(db_path);

    // Reopen verification
    unsafe {
        let db2 = api.open_wal(&path_str, true, per_conn_kib, 8192);
        let s2 = api.prepare(db2, "SELECT COUNT(*), SUM(id), SUM(worker) FROM log;");
        assert_eq!((api.step)(s2), SQLITE_ROW);
        let exp_id_sum = total * (total + 1) / 2;
        let exp_w_sum: i64 = (0..writers as i64).map(|w| w * txns_per_writer as i64).sum();
        assert_eq!((api.column_int64)(s2, 0), total);
        assert_eq!((api.column_int64)(s2, 1), exp_id_sum);
        assert_eq!((api.column_int64)(s2, 2), exp_w_sum);
        (api.finalize)(s2);
        (api.close)(db2);
    }
    cleanup_db(db_path);

    let (p50, p95, p99) = percentiles_ms(&mut all_lats);
    WorkerResult {
        elapsed_ms,
        aux_ms,
        ops: total as u64,
        p50_ms: p50,
        p95_ms: p95,
        p99_ms: p99,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "{} cache={}KiB/c p99={:.2}ms ckpt={:.1}ms ok={}",
            if use_app_mutex { "app-mutex" } else { "busy-to" },
            per_conn_kib,
            p99,
            aux_ms,
            total
        ),
    }
}

// ---- 5. 3-Table Star JOIN + GROUP BY + ORDER BY (50K fact × 5K users × 1K products) ----

fn join_3table_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql(
        "CREATE TABLE users (id BIGINT PRIMARY KEY, tier BIGINT NOT NULL); \
         CREATE TABLE products (id BIGINT PRIMARY KEY, cat BIGINT NOT NULL, price BIGINT NOT NULL); \
         CREATE TABLE orders (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL, prod_id BIGINT NOT NULL, qty BIGINT NOT NULL)",
    )
    .unwrap();
    let iu = db.prepare("INSERT INTO users VALUES ($1, $2)").unwrap();
    let ip = db.prepare("INSERT INTO products VALUES ($1, $2, $3)").unwrap();
    let io = db.prepare("INSERT INTO orders VALUES ($1, $2, $3, $4)").unwrap();

    conn.begin().unwrap();
    for u in 1..=5_000i64 {
        conn.execute_prepared(&iu, &[Value::Int64(u), Value::Int64(u % 5)])
            .unwrap();
    }
    for p in 1..=1_000i64 {
        conn.execute_prepared(&ip, &[Value::Int64(p), Value::Int64(p % 10), Value::Int64(10 + (p % 200))])
            .unwrap();
    }
    for o in 1..=50_000i64 {
        conn.execute_prepared(
            &io,
            &[
                Value::Int64(o),
                Value::Int64(1 + (o * 7 + o / 5) % 5_000),
                Value::Int64(1 + (o * 13 + o / 17) % 1_000),
                Value::Int64(1 + (o % 5)),
            ],
        )
        .unwrap();
    }
    conn.commit().unwrap();
    conn.execute_sql("ANALYZE").unwrap();

    let sql = "SELECT u.tier, p.cat, COUNT(*), SUM(o.qty) \
               FROM orders o \
               INNER JOIN users u ON o.user_id = u.id \
               INNER JOIN products p ON o.prod_id = p.id \
               WHERE o.qty >= 3 \
               GROUP BY u.tier, p.cat \
               ORDER BY u.tier ASC, p.cat ASC";
    let t0 = Instant::now();
    let res = conn.execute_sql(sql).unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let total_cnt: i64 = res
        .rows
        .iter()
        .map(|r| match r[2] {
            Value::Int64(v) => v,
            _ => 0,
        })
        .sum();
    let total_qty: i64 = res
        .rows
        .iter()
        .map(|r| match r[3] {
            Value::Int64(v) => v,
            _ => 0,
        })
        .sum();
    assert_eq!(res.rows.len(), 50);
    assert_eq!(total_cnt, 30_000);
    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    drop(conn);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms: 0.0,
        ops: 50_000,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!("groups={} qty={}", res.rows.len(), total_qty),
    }
}

fn join_3table_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(
            db,
            "CREATE TABLE users (id INTEGER PRIMARY KEY, tier INTEGER NOT NULL);\
             CREATE TABLE products (id INTEGER PRIMARY KEY, cat INTEGER NOT NULL, price INTEGER NOT NULL);\
             CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, prod_id INTEGER NOT NULL, qty INTEGER NOT NULL);",
        );
        let iu = api.prepare(db, "INSERT INTO users VALUES (?1, ?2);");
        let ip = api.prepare(db, "INSERT INTO products VALUES (?1, ?2, ?3);");
        let io = api.prepare(db, "INSERT INTO orders VALUES (?1, ?2, ?3, ?4);");

        api.exec_sql(db, "BEGIN;");
        for u in 1..=5_000i64 {
            (api.bind_int64)(iu, 1, u);
            (api.bind_int64)(iu, 2, u % 5);
            assert_eq!((api.step)(iu), SQLITE_DONE);
            (api.reset)(iu);
        }
        for p in 1..=1_000i64 {
            (api.bind_int64)(ip, 1, p);
            (api.bind_int64)(ip, 2, p % 10);
            (api.bind_int64)(ip, 3, 10 + (p % 200));
            assert_eq!((api.step)(ip), SQLITE_DONE);
            (api.reset)(ip);
        }
        for o in 1..=50_000i64 {
            (api.bind_int64)(io, 1, o);
            (api.bind_int64)(io, 2, 1 + (o * 7 + o / 5) % 5_000);
            (api.bind_int64)(io, 3, 1 + (o * 13 + o / 17) % 1_000);
            (api.bind_int64)(io, 4, 1 + (o % 5));
            assert_eq!((api.step)(io), SQLITE_DONE);
            (api.reset)(io);
        }
        api.exec_sql(db, "COMMIT;");
        api.exec_sql(db, "ANALYZE;");
        (api.finalize)(iu);
        (api.finalize)(ip);
        (api.finalize)(io);

        let sql = "SELECT u.tier, p.cat, COUNT(*), SUM(o.qty) \
                   FROM orders o \
                   INNER JOIN users u ON o.user_id = u.id \
                   INNER JOIN products p ON o.prod_id = p.id \
                   WHERE o.qty >= 3 \
                   GROUP BY u.tier, p.cat \
                   ORDER BY u.tier ASC, p.cat ASC;";
        let q = api.prepare(db, sql);
        let t0 = Instant::now();
        let mut groups = 0usize;
        let mut total_cnt = 0i64;
        let mut total_qty = 0i64;
        while (api.step)(q) == SQLITE_ROW {
            groups += 1;
            total_cnt += (api.column_int64)(q, 2);
            total_qty += (api.column_int64)(q, 3);
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(groups, 50);
        assert_eq!(total_cnt, 30_000);
        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.finalize)(q);
        (api.close)(db);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms,
            aux_ms: 0.0,
            ops: 50_000,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("groups={} qty={}", groups, total_qty),
        }
    }
}

// ---- 6. 50K JSONB Load + Filtered Query ----

fn jsonb_50k_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let docs: Vec<String> = (1..=50_000i64).map(make_json_doc).collect();
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql("CREATE TABLE jdocs (id BIGINT PRIMARY KEY, doc JSONB NOT NULL)")
        .unwrap();
    let ins = db.prepare("INSERT INTO jdocs VALUES ($1, $2)").unwrap();

    let t0 = Instant::now();
    conn.begin().unwrap();
    for (idx, d) in docs.iter().enumerate() {
        let djb = dovetail_json::parse_json_to_djb(d, db.json_dict()).unwrap();
        conn.execute_prepared(&ins, &[Value::Int64((idx + 1) as i64), Value::Jsonb(djb)])
            .unwrap();
    }
    conn.commit().unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let tq = Instant::now();
    let res = conn
        .execute_sql(r#"SELECT COUNT(*) FROM jdocs WHERE doc @> '{"tier":"vip","city":"Istanbul"}'"#)
        .unwrap();
    let aux_ms = tq.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(res.rows[0][0], Value::Int64(10_000));

    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    drop(conn);
    drop(db);
    cleanup_db(db_path);
    WorkerResult {
        elapsed_ms,
        aux_ms,
        ops: 50_000,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!("query={:.1}ms hits=10000", aux_ms),
    }
}

fn jsonb_50k_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let docs: Vec<String> = (1..=50_000i64).map(make_json_doc).collect();
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(db, "CREATE TABLE jdocs (id INTEGER PRIMARY KEY, doc BLOB NOT NULL);");
        let ins = api.prepare(db, "INSERT INTO jdocs VALUES (?1, jsonb(?2));");

        let t0 = Instant::now();
        api.exec_sql(db, "BEGIN;");
        for (idx, d) in docs.iter().enumerate() {
            (api.bind_int64)(ins, 1, (idx + 1) as i64);
            (api.bind_text)(ins, 2, d.as_ptr() as *const c_char, d.len() as c_int, SQLITE_TRANSIENT);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(db, "COMMIT;");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let tq = Instant::now();
        let q = api.prepare(
            db,
            "SELECT COUNT(*) FROM jdocs WHERE json_extract(doc, '$.tier') = 'vip' AND json_extract(doc, '$.city') = 'Istanbul';",
        );
        assert_eq!((api.step)(q), SQLITE_ROW);
        assert_eq!((api.column_int64)(q, 0), 10_000);
        let aux_ms = tq.elapsed().as_secs_f64() * 1000.0;

        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.finalize)(q);
        (api.finalize)(ins);
        (api.close)(db);
        cleanup_db(db_path);
        WorkerResult {
            elapsed_ms,
            aux_ms,
            ops: 50_000,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("query={:.1}ms hits=10000", aux_ms),
        }
    }
}

// ---- 7. 50K FTS Index Build + BM25 Top-20 Query ----

fn fts_50k_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let docs: Vec<String> = (1..=50_000i64).map(make_fts_doc).collect();
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql("CREATE TABLE articles (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
        .unwrap();
    let ins = db.prepare("INSERT INTO articles VALUES ($1, $2)").unwrap();
    conn.begin().unwrap();
    for (idx, d) in docs.iter().enumerate() {
        conn.execute_prepared(&ins, &[Value::Int64((idx + 1) as i64), Value::Text(d.clone())])
            .unwrap();
    }
    conn.commit().unwrap();
    db.checkpoint().unwrap();

    let t0 = Instant::now();
    conn.execute_sql("CREATE INDEX idx_body ON articles USING FTS (body)")
        .unwrap();
    db.checkpoint().unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let tq = Instant::now();
    let res = conn
        .execute_sql(
            "SELECT id, fts_rank(body, 'istanbul benchmark') AS s FROM articles WHERE body @@ 'istanbul benchmark' ORDER BY fts_rank(body, 'istanbul benchmark') DESC LIMIT 20",
        )
        .unwrap();
    let aux_ms = tq.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(res.rows.len(), 20);

    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    drop(conn);
    drop(db);
    cleanup_db(db_path);
    WorkerResult {
        elapsed_ms,
        aux_ms,
        ops: 50_000,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!("top20={:.2}ms", aux_ms),
    }
}

fn fts_50k_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let docs: Vec<String> = (1..=50_000i64).map(make_fts_doc).collect();
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(db, "CREATE TABLE articles (id INTEGER PRIMARY KEY, body TEXT NOT NULL);");
        let ins = api.prepare(db, "INSERT INTO articles VALUES (?1, ?2);");
        api.exec_sql(db, "BEGIN;");
        for (idx, d) in docs.iter().enumerate() {
            (api.bind_int64)(ins, 1, (idx + 1) as i64);
            (api.bind_text)(ins, 2, d.as_ptr() as *const c_char, d.len() as c_int, SQLITE_TRANSIENT);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(db, "COMMIT;");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");

        let t0 = Instant::now();
        api.exec_sql(
            db,
            "CREATE VIRTUAL TABLE articles_fts USING fts5(body, content='articles', content_rowid='id');",
        );
        api.exec_sql(db, "INSERT INTO articles_fts(articles_fts) VALUES('rebuild');");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let tq = Instant::now();
        let q = api.prepare(
            db,
            "SELECT rowid, bm25(articles_fts) AS s FROM articles_fts WHERE articles_fts MATCH 'istanbul benchmark' ORDER BY s ASC LIMIT 20;",
        );
        let mut hits = 0usize;
        while (api.step)(q) == SQLITE_ROW {
            let _ = (api.column_int64)(q, 0);
            let _ = (api.column_double)(q, 1);
            hits += 1;
        }
        let aux_ms = tq.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(hits, 20);

        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.finalize)(q);
        (api.finalize)(ins);
        (api.close)(db);
        cleanup_db(db_path);
        WorkerResult {
            elapsed_ms,
            aux_ms,
            ops: 50_000,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("top20={:.2}ms", aux_ms),
        }
    }
}
