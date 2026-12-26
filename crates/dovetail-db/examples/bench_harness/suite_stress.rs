use std::ffi::{c_char, c_int};
use std::path::Path;
use std::sync::{Arc, Barrier, Mutex};
use std::time::Instant;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_wal::SyncMode;

use crate::platform::{
    cleanup_db, current_process_memory, harness_p99_scale, harness_sqlite_cache_equal_total,
    harness_sqlite_writer_app_mutex, mib_u64, mib_usize, percentiles_ms, total_db_disk_bytes,
    Rng64, WorkerResult,
};
use crate::sqlite_ffi::{SqliteApi, SQLITE_DONE, SQLITE_ROW, SQLITE_TRANSIENT};

fn dt_opts(pages: usize, sync_full: bool, ckpt_bytes: u64) -> DatabaseOptions {
    DatabaseOptions {
        buffer_pool_pages: pages,
        sync_mode: if sync_full {
            SyncMode::Full
        } else {
            SyncMode::Normal
        },
        wal_checkpoint_threshold_bytes: ckpt_bytes,
        ..DatabaseOptions::default()
    }
}

pub fn run(scenario: &str, engine: &str, db_path: &Path) -> WorkerResult {
    match (scenario, engine) {
        ("stress_random_pk_250k", "dovetail") => random_pk_250k_dt(db_path),
        ("stress_random_pk_250k", "sqlite") => random_pk_250k_sq(db_path),
        ("stress_churn_vacuum", "dovetail") => churn_vacuum_dt(db_path),
        ("stress_churn_vacuum", "sqlite") => churn_vacuum_sq(db_path),
        ("stress_ycsb_mixed_8r4w", "dovetail") => ycsb_mixed_8r4w_dt(db_path),
        ("stress_ycsb_mixed_8r4w", "sqlite") => ycsb_mixed_8r4w_sq(db_path),
        ("stress_long_snapshot_gc", "dovetail") => long_snapshot_gc_dt(db_path),
        ("stress_long_snapshot_gc", "sqlite") => long_snapshot_gc_sq(db_path),
        ("stress_secondary_idx_100k", "dovetail") => secondary_idx_100k_dt(db_path),
        ("stress_secondary_idx_100k", "sqlite") => secondary_idx_100k_sq(db_path),
        ("stress_wal_recovery", "dovetail") => wal_recovery_dt(db_path),
        ("stress_wal_recovery", "sqlite") => wal_recovery_sq(db_path),
        ("stress_overflow_blobs", "dovetail") => overflow_blobs_dt(db_path),
        ("stress_overflow_blobs", "sqlite") => overflow_blobs_sq(db_path),
        _ => panic!("unknown stress scenario/engine: {}/{}", scenario, engine),
    }
}

// ---- 1. Shuffled/Random PK 250K Insert (16 MiB cache -> real 50/50 splits & eviction) + 20K Zipfian Reads ----

fn random_pk_250k_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    const N: usize = 250_000;
    let mut keys: Vec<i64> = (1..=N as i64).collect();
    let mut rng = Rng64::new(0xDEAD_BEEF_1234);
    rng.shuffle(&mut keys);

    let db = Arc::new(Database::open(db_path, dt_opts(1024, false, 0)).unwrap()); // 16 MiB cap
    let mut conn = Connection::new(db.clone());
    conn.execute_sql(
        "CREATE TABLE rkv (id BIGINT PRIMARY KEY, score BIGINT NOT NULL, payload TEXT NOT NULL)",
    )
    .unwrap();
    let ins = db.prepare("INSERT INTO rkv VALUES ($1, $2, $3)").unwrap();

    let t0 = Instant::now();
    let mut params = vec![Value::Null; 3];
    for chunk in keys.chunks(4096) {
        conn.begin().unwrap();
        for &id in chunk {
            params[0] = Value::Int64(id);
            params[1] = Value::Int64((id * 73) % 10000);
            params[2] = Value::Text(format!("rnd_payload_record_{:08}_padding_data_xyz", id));
            conn.execute_prepared(&ins, &params).unwrap();
        }
        conn.commit().unwrap();
    }
    db.checkpoint().unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // 20,000 Zipfian (80/20 skewed) PK reads
    let sel = db
        .prepare("SELECT id, score, payload FROM rkv WHERE id = $1")
        .unwrap();
    let mut rrng = Rng64::new(0xCAFE_9999);
    let mut sum = 0i64;
    let tr = Instant::now();
    for _ in 0..20_000 {
        let k = rrng.skewed_id(N as i64);
        let res = conn.execute_prepared(&sel, &[Value::Int64(k)]).unwrap();
        assert_eq!(res.rows.len(), 1);
        if let Value::Int64(sc) = res.rows[0][1] {
            sum += sc;
        }
    }
    let aux_ms = tr.elapsed().as_secs_f64() * 1000.0;
    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(conn);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms,
        ops: N as u64,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!("zipf20k={:.1}ms sum={}", aux_ms, sum),
    }
}

fn random_pk_250k_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    const N: usize = 250_000;
    let mut keys: Vec<i64> = (1..=N as i64).collect();
    let mut rng = Rng64::new(0xDEAD_BEEF_1234);
    rng.shuffle(&mut keys);

    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 16384, 0); // 16 MiB cap
        api.exec_sql(
            db,
            "CREATE TABLE rkv (id INTEGER PRIMARY KEY, score INTEGER NOT NULL, payload TEXT NOT NULL);",
        );
        let ins = api.prepare(db, "INSERT INTO rkv VALUES (?1, ?2, ?3);");

        let t0 = Instant::now();
        for chunk in keys.chunks(4096) {
            api.exec_sql(db, "BEGIN;");
            for &id in chunk {
                let pl = format!("rnd_payload_record_{:08}_padding_data_xyz", id);
                (api.bind_int64)(ins, 1, id);
                (api.bind_int64)(ins, 2, (id * 73) % 10000);
                (api.bind_text)(ins, 3, pl.as_ptr() as *const c_char, pl.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins), SQLITE_DONE);
                (api.reset)(ins);
            }
            api.exec_sql(db, "COMMIT;");
        }
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        (api.finalize)(ins);

        let sel = api.prepare(db, "SELECT id, score, payload FROM rkv WHERE id = ?1;");
        let mut rrng = Rng64::new(0xCAFE_9999);
        let mut sum = 0i64;
        let tr = Instant::now();
        for _ in 0..20_000 {
            let k = rrng.skewed_id(N as i64);
            (api.bind_int64)(sel, 1, k);
            assert_eq!((api.step)(sel), SQLITE_ROW);
            sum += (api.column_int64)(sel, 1);
            let _ = (api.column_text)(sel, 2);
            assert_eq!((api.step)(sel), SQLITE_DONE);
            (api.reset)(sel);
        }
        let aux_ms = tr.elapsed().as_secs_f64() * 1000.0;
        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.finalize)(sel);
        (api.close)(db);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms,
            aux_ms,
            ops: N as u64,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("zipf20k={:.1}ms sum={}", aux_ms, sum),
        }
    }
}

// ---- 2. Database Aging: 100K Insert -> 50K Update -> 50K Delete -> 50K Insert -> VACUUM ----

fn churn_vacuum_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql("CREATE TABLE churn (id BIGINT PRIMARY KEY, val BIGINT, body TEXT)")
        .unwrap();
    let ins = db.prepare("INSERT INTO churn VALUES ($1, $2, $3)").unwrap();

    let t0 = Instant::now();
    // Insert 100K
    for base in (1..=100_000i64).step_by(4096) {
        conn.begin().unwrap();
        let end = (base + 4095).min(100_000);
        for id in base..=end {
            conn.execute_prepared(
                &ins,
                &[Value::Int64(id), Value::Int64(id % 1000), Value::Text(format!("initial_row_text_{:07}", id))],
            )
            .unwrap();
        }
        conn.commit().unwrap();
    }
    // Update 50K (odd IDs -> longer text!)
    conn.execute_sql("UPDATE churn SET val = val + 1, body = 'updated_much_longer_payload_causing_page_splits_and_growth' WHERE id <= 50000")
        .unwrap();
    // Delete 50K (even/upper IDs)
    conn.execute_sql("DELETE FROM churn WHERE id > 50000")
        .unwrap();
    // Insert 50K new IDs (100001..150000)
    for base in (100_001..=150_000i64).step_by(4096) {
        conn.begin().unwrap();
        let end = (base + 4095).min(150_000);
        for id in base..=end {
            conn.execute_prepared(
                &ins,
                &[Value::Int64(id), Value::Int64(id % 1000), Value::Text(format!("refill_row_text_{:07}", id))],
            )
            .unwrap();
        }
        conn.commit().unwrap();
    }
    db.checkpoint().unwrap();
    let pre_disk = total_db_disk_bytes(db_path);

    let tv = Instant::now();
    conn.execute_sql("VACUUM").unwrap();
    db.checkpoint().unwrap();
    let aux_ms = tv.elapsed().as_secs_f64() * 1000.0;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let post_disk = total_db_disk_bytes(db_path);

    let chk = conn.execute_sql("SELECT COUNT(*) FROM churn").unwrap();
    assert_eq!(chk.rows[0][0], Value::Int64(100_000));
    let (live, peak, _) = current_process_memory();
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(conn);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms,
        ops: 250_000,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: post_disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "vac={:.1}ms disk:{:.1}M->{:.1}M",
            aux_ms,
            mib_u64(pre_disk),
            mib_u64(post_disk)
        ),
    }
}

fn churn_vacuum_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(db, "CREATE TABLE churn (id INTEGER PRIMARY KEY, val INTEGER, body TEXT);");
        let ins = api.prepare(db, "INSERT INTO churn VALUES (?1, ?2, ?3);");

        let t0 = Instant::now();
        for base in (1..=100_000i64).step_by(4096) {
            api.exec_sql(db, "BEGIN;");
            let end = (base + 4095).min(100_000);
            for id in base..=end {
                let b = format!("initial_row_text_{:07}", id);
                (api.bind_int64)(ins, 1, id);
                (api.bind_int64)(ins, 2, id % 1000);
                (api.bind_text)(ins, 3, b.as_ptr() as *const c_char, b.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins), SQLITE_DONE);
                (api.reset)(ins);
            }
            api.exec_sql(db, "COMMIT;");
        }
        api.exec_sql(
            db,
            "UPDATE churn SET val = val + 1, body = 'updated_much_longer_payload_causing_page_splits_and_growth' WHERE id <= 50000;",
        );
        api.exec_sql(db, "DELETE FROM churn WHERE id > 50000;");
        for base in (100_001..=150_000i64).step_by(4096) {
            api.exec_sql(db, "BEGIN;");
            let end = (base + 4095).min(150_000);
            for id in base..=end {
                let b = format!("refill_row_text_{:07}", id);
                (api.bind_int64)(ins, 1, id);
                (api.bind_int64)(ins, 2, id % 1000);
                (api.bind_text)(ins, 3, b.as_ptr() as *const c_char, b.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins), SQLITE_DONE);
                (api.reset)(ins);
            }
            api.exec_sql(db, "COMMIT;");
        }
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let pre_disk = total_db_disk_bytes(db_path);

        let tv = Instant::now();
        api.exec_sql(db, "VACUUM;");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let aux_ms = tv.elapsed().as_secs_f64() * 1000.0;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let post_disk = total_db_disk_bytes(db_path);

        let chk = api.prepare(db, "SELECT COUNT(*) FROM churn;");
        assert_eq!((api.step)(chk), SQLITE_ROW);
        assert_eq!((api.column_int64)(chk, 0), 100_000);
        (api.finalize)(chk);
        (api.finalize)(ins);
        let (live, peak, _) = current_process_memory();
        (api.close)(db);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms,
            aux_ms,
            ops: 250_000,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: post_disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!(
                "vac={:.1}ms disk:{:.1}M->{:.1}M",
                aux_ms,
                mib_u64(pre_disk),
                mib_u64(post_disk)
            ),
        }
    }
}

// ---- 3. Mixed Concurrency YCSB: 8 Concurrent Zipfian Readers + 4 Durable WAL+FULL Writers ----

fn ycsb_mixed_8r4w_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    const INIT_ROWS: i64 = 20_000;
    const READERS: usize = 8;
    const WRITERS: usize = 4;
    let p99_scale = harness_p99_scale();
    let reads_per_thread: usize = 500 * p99_scale;
    let writes_per_thread: usize = 50 * p99_scale;

    let db = Arc::new(Database::open(db_path, dt_opts(4096, true, 32 * 1024 * 1024)).unwrap());
    {
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE acc (id BIGINT PRIMARY KEY, bal BIGINT NOT NULL, tag TEXT)")
            .unwrap();
        let ins = db.prepare("INSERT INTO acc VALUES ($1, $2, $3)").unwrap();
        conn.begin().unwrap();
        for i in 1..=INIT_ROWS {
            conn.execute_prepared(&ins, &[Value::Int64(i), Value::Int64(1000), Value::Text("init".into())])
                .unwrap();
        }
        conn.commit().unwrap();
    }

    let sel_prep = Arc::new(db.prepare("SELECT id, bal, tag FROM acc WHERE id = $1").unwrap());
    let upd_prep = Arc::new(db.prepare("UPDATE acc SET bal = $1 WHERE id = $2").unwrap());
    let start_b = Arc::new(Barrier::new(READERS + WRITERS + 1));
    let done_b = Arc::new(Barrier::new(READERS + WRITERS + 1));

    let mut r_handles = Vec::new();
    for r in 0..READERS {
        let db_c = db.clone();
        let sp = sel_prep.clone();
        let sb = start_b.clone();
        let eb = done_b.clone();
        r_handles.push(std::thread::spawn(move || {
            let mut conn = Connection::new(db_c);
            let mut rng = Rng64::new(0x1000 + r as u64);
            let mut lats = Vec::with_capacity(reads_per_thread);
            sb.wait();
            for _ in 0..reads_per_thread {
                let k = rng.skewed_id(INIT_ROWS);
                let t0 = Instant::now();
                let res = conn.execute_prepared(&sp, &[Value::Int64(k)]).unwrap();
                assert_eq!(res.rows.len(), 1);
                lats.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            eb.wait();
            lats
        }));
    }

    let mut w_handles = Vec::new();
    for w in 0..WRITERS {
        let db_c = db.clone();
        let up = upd_prep.clone();
        let sb = start_b.clone();
        let eb = done_b.clone();
        w_handles.push(std::thread::spawn(move || {
            let mut conn = Connection::new(db_c);
            let mut lats = Vec::with_capacity(writes_per_thread);
            sb.wait();
            for j in 0..writes_per_thread {
                // Disjoint writer hot keys so we measure storage concurrency rather than app-level conflict aborts
                let k = 1 + ((w * 500 + j) as i64) % INIT_ROWS;
                let t0 = Instant::now();
                conn.begin().unwrap();
                conn.execute_prepared(&up, &[Value::Int64(1000 + j as i64), Value::Int64(k)])
                    .unwrap();
                conn.commit().unwrap();
                lats.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            eb.wait();
            lats
        }));
    }

    start_b.wait();
    let t0 = Instant::now();
    done_b.wait();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut r_lats = Vec::new();
    for h in r_handles {
        r_lats.extend(h.join().unwrap());
    }
    let mut w_lats = Vec::new();
    for h in w_handles {
        w_lats.extend(h.join().unwrap());
    }
    let (_, _, r_p99) = percentiles_ms(&mut r_lats);
    let (w_p50, w_p95, w_p99) = percentiles_ms(&mut w_lats);
    let (_, wio, _) = db.io_stats();
    let (live, peak, _) = current_process_memory();
    db.checkpoint().unwrap();
    let disk = total_db_disk_bytes(db_path);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms: r_p99,
        ops: (READERS * reads_per_thread + WRITERS * writes_per_thread) as u64,
        p50_ms: w_p50,
        p95_ms: w_p95,
        p99_ms: w_p99,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "r_p99={:.2}ms w_p99={:.2}ms syncs={}",
            r_p99, w_p99, wio.sync_calls
        ),
    }
}

fn ycsb_mixed_8r4w_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    const INIT_ROWS: i64 = 20_000;
    const READERS: usize = 8;
    const WRITERS: usize = 4;
    let p99_scale = harness_p99_scale();
    let reads_per_thread: usize = 500 * p99_scale;
    let writes_per_thread: usize = 50 * p99_scale;
    let total_conns = (READERS + WRITERS) as i64;
    let per_conn_kib = if harness_sqlite_cache_equal_total() {
        (65536 / total_conns).max(1024)
    } else {
        65536
    };
    let use_app_mutex = harness_sqlite_writer_app_mutex();

    let api = Arc::new(SqliteApi::load_default().expect("sqlite3 library not found"));
    let p_str = db_path.to_string_lossy().to_string();
    unsafe {
        let setup = api.open_wal(&p_str, true, per_conn_kib, 8192);
        api.exec_sql(setup, "CREATE TABLE acc (id INTEGER PRIMARY KEY, bal INTEGER NOT NULL, tag TEXT);");
        let ins = api.prepare(setup, "INSERT INTO acc VALUES (?1, ?2, ?3);");
        api.exec_sql(setup, "BEGIN;");
        for i in 1..=INIT_ROWS {
            (api.bind_int64)(ins, 1, i);
            (api.bind_int64)(ins, 2, 1000);
            (api.bind_text)(ins, 3, b"init".as_ptr() as *const c_char, 4, SQLITE_TRANSIENT);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(setup, "COMMIT;");
        (api.finalize)(ins);
        (api.close)(setup);
    }

    let start_b = Arc::new(Barrier::new(READERS + WRITERS + 1));
    let done_b = Arc::new(Barrier::new(READERS + WRITERS + 1));
    let app_wlock: Option<Arc<Mutex<()>>> = if use_app_mutex {
        Some(Arc::new(Mutex::new(())))
    } else {
        None
    };

    let mut r_handles = Vec::new();
    for r in 0..READERS {
        let api_c = api.clone();
        let pc = p_str.clone();
        let sb = start_b.clone();
        let eb = done_b.clone();
        r_handles.push(std::thread::spawn(move || unsafe {
            let conn = api_c.open_wal(&pc, true, per_conn_kib, 8192);
            let sel = api_c.prepare(conn, "SELECT id, bal, tag FROM acc WHERE id = ?1;");
            let mut rng = Rng64::new(0x1000 + r as u64);
            let mut lats = Vec::with_capacity(reads_per_thread);
            sb.wait();
            for _ in 0..reads_per_thread {
                let k = rng.skewed_id(INIT_ROWS);
                let t0 = Instant::now();
                (api_c.bind_int64)(sel, 1, k);
                assert_eq!((api_c.step)(sel), SQLITE_ROW);
                let _ = (api_c.column_int64)(sel, 1);
                let _ = (api_c.column_text)(sel, 2);
                assert_eq!((api_c.step)(sel), SQLITE_DONE);
                (api_c.reset)(sel);
                lats.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            eb.wait();
            (api_c.finalize)(sel);
            (api_c.close)(conn);
            lats
        }));
    }

    let mut w_handles = Vec::new();
    for w in 0..WRITERS {
        let api_c = api.clone();
        let pc = p_str.clone();
        let sb = start_b.clone();
        let eb = done_b.clone();
        let wl = app_wlock.clone();
        w_handles.push(std::thread::spawn(move || unsafe {
            let conn = api_c.open_wal(&pc, true, per_conn_kib, 8192);
            let upd = api_c.prepare(conn, "UPDATE acc SET bal = ?1 WHERE id = ?2;");
            let mut lats = Vec::with_capacity(writes_per_thread);
            sb.wait();
            for j in 0..writes_per_thread {
                let k = 1 + ((w * 500 + j) as i64) % INIT_ROWS;
                let t0 = Instant::now();
                let _g = wl.as_ref().map(|m| m.lock().unwrap());
                api_c.exec_sql(conn, "BEGIN IMMEDIATE;");
                (api_c.bind_int64)(upd, 1, 1000 + j as i64);
                (api_c.bind_int64)(upd, 2, k);
                assert_eq!((api_c.step)(upd), SQLITE_DONE);
                (api_c.reset)(upd);
                api_c.exec_sql(conn, "COMMIT;");
                drop(_g);
                lats.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            eb.wait();
            (api_c.finalize)(upd);
            (api_c.close)(conn);
            lats
        }));
    }

    start_b.wait();
    let t0 = Instant::now();
    done_b.wait();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut r_lats = Vec::new();
    for h in r_handles {
        r_lats.extend(h.join().unwrap());
    }
    let mut w_lats = Vec::new();
    for h in w_handles {
        w_lats.extend(h.join().unwrap());
    }
    let (_, _, r_p99) = percentiles_ms(&mut r_lats);
    let (w_p50, w_p95, w_p99) = percentiles_ms(&mut w_lats);
    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    unsafe {
        let ck = api.open_wal(&p_str, true, per_conn_kib, 8192);
        api.verify_integrity_ok(ck);
        (api.close)(ck);
    }
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms: r_p99,
        ops: (READERS * reads_per_thread + WRITERS * writes_per_thread) as u64,
        p50_ms: w_p50,
        p95_ms: w_p95,
        p99_ms: w_p99,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "r_p99={:.2}ms w_p99={:.2}ms cache={}KiB/c",
            r_p99, w_p99, per_conn_kib
        ),
    }
}

// ---- 4. Long-Lived Snapshot + 20K Hot-Row Updates (MVCC VersionStore GC / RAM Growth Test) ----

fn long_snapshot_gc_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0)).unwrap());
    let mut writer = Connection::new(db.clone());
    let mut reader = Connection::new(db.clone());

    writer
        .execute_sql("CREATE TABLE hot (id BIGINT PRIMARY KEY, val BIGINT, pad TEXT)")
        .unwrap();
    let ins = db.prepare("INSERT INTO hot VALUES ($1, $2, $3)").unwrap();
    writer.begin().unwrap();
    for i in 1..=1_000i64 {
        writer
            .execute_prepared(&ins, &[Value::Int64(i), Value::Int64(i), Value::Text("p".repeat(64))])
            .unwrap();
    }
    writer.commit().unwrap();

    // Open long-lived snapshot reader
    reader.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    let init_sum = reader.execute_sql("SELECT SUM(val) FROM hot").unwrap().rows[0][0].clone();
    assert_eq!(crate::platform::whole(&init_sum), 500_500);

    let upd = db.prepare("UPDATE hot SET val = $1 WHERE id = $2").unwrap();
    let t0 = Instant::now();
    for round in 1..=20i64 {
        writer.begin().unwrap();
        for id in 1..=1_000i64 {
            writer
                .execute_prepared(&upd, &[Value::Int64(id + round * 1000), Value::Int64(id)])
                .unwrap();
        }
        writer.commit().unwrap();
    }
    let (rss_held, _, _) = current_process_memory();

    // Verify long-lived snapshot STILL sees exact original sum!
    let snap_sum = reader.execute_sql("SELECT SUM(val) FROM hot").unwrap().rows[0][0].clone();
    assert_eq!(crate::platform::whole(&snap_sum), 500_500);
    reader.commit().unwrap();

    // Trigger post-snapshot GC & verify fresh sum
    writer.begin().unwrap();
    writer
        .execute_prepared(&upd, &[Value::Int64(999_999), Value::Int64(1)])
        .unwrap();
    writer.commit().unwrap();
    db.checkpoint().unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(reader);
    drop(writer);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms: 0.0,
        ops: 20_000,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!("held={:.1}M after={:.1}M", mib_usize(rss_held), mib_usize(live)),
    }
}

fn long_snapshot_gc_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    let p_str = db_path.to_string_lossy().to_string();
    unsafe {
        let writer = api.open_wal(&p_str, false, 65536, 0);
        let reader = api.open_wal(&p_str, false, 65536, 0);
        api.exec_sql(writer, "CREATE TABLE hot (id INTEGER PRIMARY KEY, val INTEGER, pad TEXT);");
        let ins = api.prepare(writer, "INSERT INTO hot VALUES (?1, ?2, ?3);");
        let pad = "p".repeat(64);
        api.exec_sql(writer, "BEGIN;");
        for i in 1..=1_000i64 {
            (api.bind_int64)(ins, 1, i);
            (api.bind_int64)(ins, 2, i);
            (api.bind_text)(ins, 3, pad.as_ptr() as *const c_char, pad.len() as c_int, SQLITE_TRANSIENT);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(writer, "COMMIT;");
        (api.finalize)(ins);

        api.exec_sql(reader, "BEGIN;");
        let rsum = api.prepare(reader, "SELECT SUM(val) FROM hot;");
        assert_eq!((api.step)(rsum), SQLITE_ROW);
        assert_eq!((api.column_int64)(rsum, 0), 500_500);
        (api.reset)(rsum);

        let upd = api.prepare(writer, "UPDATE hot SET val = ?1 WHERE id = ?2;");
        let t0 = Instant::now();
        for round in 1..=20i64 {
            api.exec_sql(writer, "BEGIN IMMEDIATE;");
            for id in 1..=1_000i64 {
                (api.bind_int64)(upd, 1, id + round * 1000);
                (api.bind_int64)(upd, 2, id);
                assert_eq!((api.step)(upd), SQLITE_DONE);
                (api.reset)(upd);
            }
            api.exec_sql(writer, "COMMIT;");
        }
        let (rss_held, _, _) = current_process_memory();

        assert_eq!((api.step)(rsum), SQLITE_ROW);
        assert_eq!((api.column_int64)(rsum, 0), 500_500);
        (api.finalize)(rsum);
        api.exec_sql(reader, "COMMIT;");

        api.exec_sql(writer, "PRAGMA wal_checkpoint(TRUNCATE);");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.finalize)(upd);
        (api.close)(reader);
        (api.close)(writer);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms,
            aux_ms: 0.0,
            ops: 20_000,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("held={:.1}M after={:.1}M", mib_usize(rss_held), mib_usize(live)),
        }
    }
}

// ---- 5. Multi-Secondary-Index Write Amplification (100K Insert + 5K Update) + 500 Range Scans ----

fn secondary_idx_100k_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql(
        "CREATE TABLE idx_t (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL, score BIGINT NOT NULL, tag TEXT); \
         CREATE INDEX idx_score ON idx_t(score); \
         CREATE INDEX idx_user ON idx_t(user_id)",
    )
    .unwrap();
    let ins = db.prepare("INSERT INTO idx_t VALUES ($1, $2, $3, $4)").unwrap();

    let t0 = Instant::now();
    for base in (1..=100_000i64).step_by(4096) {
        conn.begin().unwrap();
        let end = (base + 4095).min(100_000);
        for id in base..=end {
            conn.execute_prepared(
                &ins,
                &[
                    Value::Int64(id),
                    Value::Int64((id * 17) % 20_000),
                    Value::Int64((id * 73) % 100_000),
                    Value::Text("row".into()),
                ],
            )
            .unwrap();
        }
        conn.commit().unwrap();
    }
    conn.execute_sql("UPDATE idx_t SET score = score + 1 WHERE id <= 5000")
        .unwrap();
    let write_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let rq = db
        .prepare("SELECT COUNT(*), SUM(score) FROM idx_t WHERE score >= $1 AND score <= $2")
        .unwrap();
    let tr = Instant::now();
    let mut hits = 0i64;
    for q in 0..500i64 {
        let lo = (q * 197) % 99_000;
        let res = conn
            .execute_prepared(&rq, &[Value::Int64(lo), Value::Int64(lo + 100)])
            .unwrap();
        if let Value::Int64(c) = res.rows[0][0] {
            hits += c;
        }
    }
    let aux_ms = tr.elapsed().as_secs_f64() * 1000.0;
    db.checkpoint().unwrap();
    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(conn);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms: write_ms,
        aux_ms,
        ops: 105_500,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!("range500={:.1}ms hits={}", aux_ms, hits),
    }
}

fn secondary_idx_100k_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(
            db,
            "CREATE TABLE idx_t (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, score INTEGER NOT NULL, tag TEXT);\
             CREATE INDEX idx_score ON idx_t(score);\
             CREATE INDEX idx_user ON idx_t(user_id);",
        );
        let ins = api.prepare(db, "INSERT INTO idx_t VALUES (?1, ?2, ?3, ?4);");

        let t0 = Instant::now();
        for base in (1..=100_000i64).step_by(4096) {
            api.exec_sql(db, "BEGIN;");
            let end = (base + 4095).min(100_000);
            for id in base..=end {
                (api.bind_int64)(ins, 1, id);
                (api.bind_int64)(ins, 2, (id * 17) % 20_000);
                (api.bind_int64)(ins, 3, (id * 73) % 100_000);
                (api.bind_text)(ins, 4, b"row".as_ptr() as *const c_char, 3, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins), SQLITE_DONE);
                (api.reset)(ins);
            }
            api.exec_sql(db, "COMMIT;");
        }
        api.exec_sql(db, "UPDATE idx_t SET score = score + 1 WHERE id <= 5000;");
        let write_ms = t0.elapsed().as_secs_f64() * 1000.0;
        (api.finalize)(ins);

        let rq = api.prepare(
            db,
            "SELECT COUNT(*), SUM(score) FROM idx_t WHERE score >= ?1 AND score <= ?2;",
        );
        let tr = Instant::now();
        let mut hits = 0i64;
        for q in 0..500i64 {
            let lo = (q * 197) % 99_000;
            (api.bind_int64)(rq, 1, lo);
            (api.bind_int64)(rq, 2, lo + 100);
            assert_eq!((api.step)(rq), SQLITE_ROW);
            hits += (api.column_int64)(rq, 0);
            let _ = (api.column_int64)(rq, 1);
            (api.reset)(rq);
        }
        let aux_ms = tr.elapsed().as_secs_f64() * 1000.0;
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.finalize)(rq);
        (api.close)(db);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms: write_ms,
            aux_ms,
            ops: 105_500,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("range500={:.1}ms hits={}", aux_ms, hits),
        }
    }
}

// ---- 6. Uncheckpointed WAL Recovery Replay Time (100K rows in WAL, zero checkpoint before reopen!) ----

fn wal_recovery_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let snap_copy = db_path.with_extension("rec_dtdb");
    cleanup_db(&snap_copy);

    {
        let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0)).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE rec (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
            .unwrap();
        db.checkpoint().unwrap(); // Persist schema cleanly first
        let ins = db.prepare("INSERT INTO rec VALUES ($1, $2)").unwrap();
        for base in (1..=100_000i64).step_by(4096) {
            conn.begin().unwrap();
            let end = (base + 4095).min(100_000);
            for id in base..=end {
                conn.execute_prepared(
                    &ins,
                    &[Value::Int64(id), Value::Text(format!("wal_replay_payload_row_{:07}_abcdefghij", id))],
                )
                .unwrap();
            }
            conn.commit().unwrap();
        }
        // Copy uncheckpointed `.dtdb` + `.dtwal` BEFORE closing (simulates abrupt power-off with full dirty WAL!)
        std::fs::copy(db_path, &snap_copy).unwrap();
        std::fs::copy(
            format!("{}.dtwal", db_path.display()),
            format!("{}.dtwal", snap_copy.display()),
        )
        .unwrap();
        drop(conn);
        drop(db);
    }

    let wal_bytes = std::fs::metadata(format!("{}.dtwal", snap_copy.display()))
        .map(|m| m.len())
        .unwrap_or(0);
    let t0 = Instant::now();
    let db2 = Database::open(&snap_copy, dt_opts(4096, false, 0)).unwrap();
    let cnt = db2.execute_sql("SELECT COUNT(*) FROM rec").unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(cnt.rows[0][0], Value::Int64(100_000));
    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(&snap_copy);
    assert_eq!(db2.verify_integrity(false), vec!["ok".to_string()]);
    drop(db2);
    cleanup_db(db_path);
    cleanup_db(&snap_copy);

    WorkerResult {
        elapsed_ms,
        aux_ms: 0.0,
        ops: 100_000,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!("wal={:.1}M recovered=100000", mib_u64(wal_bytes)),
    }
}

fn wal_recovery_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let snap_copy = db_path.with_extension("rec_sqlite");
    cleanup_db(&snap_copy);

    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(db, "CREATE TABLE rec (id INTEGER PRIMARY KEY, body TEXT NOT NULL);");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let ins = api.prepare(db, "INSERT INTO rec VALUES (?1, ?2);");
        for base in (1..=100_000i64).step_by(4096) {
            api.exec_sql(db, "BEGIN;");
            let end = (base + 4095).min(100_000);
            for id in base..=end {
                let b = format!("wal_replay_payload_row_{:07}_abcdefghij", id);
                (api.bind_int64)(ins, 1, id);
                (api.bind_text)(ins, 2, b.as_ptr() as *const c_char, b.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins), SQLITE_DONE);
                (api.reset)(ins);
            }
            api.exec_sql(db, "COMMIT;");
        }
        // Copy main db + uncheckpointed `-wal` while writer still open (no clean-close checkpoint!)
        std::fs::copy(db_path, &snap_copy).unwrap();
        std::fs::copy(
            format!("{}-wal", db_path.display()),
            format!("{}-wal", snap_copy.display()),
        )
        .unwrap();
        (api.finalize)(ins);
        (api.close)(db);

        let wal_bytes = std::fs::metadata(format!("{}-wal", snap_copy.display()))
            .map(|m| m.len())
            .unwrap_or(0);
        let t0 = Instant::now();
        let db2 = api.open_wal(&snap_copy.to_string_lossy(), false, 65536, 0);
        let q = api.prepare(db2, "SELECT COUNT(*) FROM rec;");
        assert_eq!((api.step)(q), SQLITE_ROW);
        assert_eq!((api.column_int64)(q, 0), 100_000);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(&snap_copy);
        (api.finalize)(q);
        (api.close)(db2);
        cleanup_db(db_path);
        cleanup_db(&snap_copy);

        WorkerResult {
            elapsed_ms,
            aux_ms: 0.0,
            ops: 100_000,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("wal={:.1}M recovered=100000", mib_u64(wal_bytes)),
        }
    }
}

// ---- 7. Large Overflow Values (500 x 64 KiB -> Update 250 -> Delete 250 -> VACUUM) ----

fn make_64k_payload(i: i64, tag: &str) -> String {
    let chunk = format!(r#"{{"id":{},"tag":"{}","svc":"telemetry","status":"ok","ms":1.42}},"#, i, tag);
    let mut s = String::with_capacity(65_536);
    while s.len() + chunk.len() < 65_500 {
        s.push_str(&chunk);
    }
    s
}

fn overflow_blobs_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql("CREATE TABLE blobs (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
        .unwrap();
    let ins = db.prepare("INSERT INTO blobs VALUES ($1, $2)").unwrap();
    let upd = db.prepare("UPDATE blobs SET body = $1 WHERE id = $2").unwrap();

    let t0 = Instant::now();
    conn.begin().unwrap();
    for i in 1..=500i64 {
        conn.execute_prepared(&ins, &[Value::Int64(i), Value::Text(make_64k_payload(i, "v1"))])
            .unwrap();
    }
    conn.commit().unwrap();
    conn.begin().unwrap();
    for i in 1..=250i64 {
        conn.execute_prepared(&upd, &[Value::Text(make_64k_payload(i, "v2")), Value::Int64(i)])
            .unwrap();
    }
    conn.commit().unwrap();
    conn.execute_sql("DELETE FROM blobs WHERE id > 250").unwrap();
    db.checkpoint().unwrap();
    let pre_disk = total_db_disk_bytes(db_path);

    let tv = Instant::now();
    conn.execute_sql("VACUUM").unwrap();
    db.checkpoint().unwrap();
    let aux_ms = tv.elapsed().as_secs_f64() * 1000.0;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let post_disk = total_db_disk_bytes(db_path);

    let mut total_len = 0u64;
    let mut cnt = 0u64;
    db.execute_sql_stream("SELECT body FROM blobs", &[], |r| {
        if let Value::Text(ref s) = r[0] {
            total_len += s.len() as u64;
        }
        cnt += 1;
        true
    })
    .unwrap();
    assert_eq!(cnt, 250);
    assert!(total_len > 250 * 60_000);
    let (live, peak, _) = current_process_memory();
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(conn);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms,
        ops: 1000,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: post_disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "vac={:.1}ms disk:{:.1}M->{:.1}M",
            aux_ms,
            mib_u64(pre_disk),
            mib_u64(post_disk)
        ),
    }
}

fn overflow_blobs_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(db, "CREATE TABLE blobs (id INTEGER PRIMARY KEY, body TEXT NOT NULL);");
        let ins = api.prepare(db, "INSERT INTO blobs VALUES (?1, ?2);");
        let upd = api.prepare(db, "UPDATE blobs SET body = ?1 WHERE id = ?2;");

        let t0 = Instant::now();
        api.exec_sql(db, "BEGIN;");
        for i in 1..=500i64 {
            let b = make_64k_payload(i, "v1");
            (api.bind_int64)(ins, 1, i);
            (api.bind_text)(ins, 2, b.as_ptr() as *const c_char, b.len() as c_int, SQLITE_TRANSIENT);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(db, "COMMIT;");
        api.exec_sql(db, "BEGIN;");
        for i in 1..=250i64 {
            let b = make_64k_payload(i, "v2");
            (api.bind_text)(upd, 1, b.as_ptr() as *const c_char, b.len() as c_int, SQLITE_TRANSIENT);
            (api.bind_int64)(upd, 2, i);
            assert_eq!((api.step)(upd), SQLITE_DONE);
            (api.reset)(upd);
        }
        api.exec_sql(db, "COMMIT;");
        api.exec_sql(db, "DELETE FROM blobs WHERE id > 250;");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let pre_disk = total_db_disk_bytes(db_path);

        let tv = Instant::now();
        api.exec_sql(db, "VACUUM;");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let aux_ms = tv.elapsed().as_secs_f64() * 1000.0;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let post_disk = total_db_disk_bytes(db_path);

        let q = api.prepare(db, "SELECT body FROM blobs;");
        let mut cnt = 0u64;
        let mut total_len = 0u64;
        while (api.step)(q) == SQLITE_ROW {
            if !(api.column_text)(q, 0).is_null() {
                total_len += (api.column_bytes)(q, 0) as u64;
            }
            cnt += 1;
        }
        assert_eq!(cnt, 250);
        assert!(total_len > 250 * 60_000);
        let (live, peak, _) = current_process_memory();
        (api.finalize)(q);
        (api.finalize)(ins);
        (api.finalize)(upd);
        (api.close)(db);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms,
            aux_ms,
            ops: 1000,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: post_disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!(
                "vac={:.1}ms disk:{:.1}M->{:.1}M",
                aux_ms,
                mib_u64(pre_disk),
                mib_u64(post_disk)
            ),
        }
    }
}
