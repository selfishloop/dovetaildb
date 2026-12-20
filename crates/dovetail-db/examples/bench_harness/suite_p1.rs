use std::ffi::{c_char, c_int};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_wal::SyncMode;

use crate::platform::{
    cleanup_db, current_process_memory, mib_u64, percentiles_ms, total_db_disk_bytes, Rng64,
    WorkerResult,
};
use crate::sqlite_ffi::{SqliteApi, SQLITE_BUSY, SQLITE_DONE, SQLITE_LOCKED, SQLITE_ROW, SQLITE_TRANSIENT};

fn dt_opts(pages: usize, sync_full: bool, ckpt_bytes: u64, key: Option<[u8; 32]>) -> DatabaseOptions {
    DatabaseOptions {
        buffer_pool_pages: pages,
        sync_mode: if sync_full {
            SyncMode::Full
        } else {
            SyncMode::Normal
        },
        wal_checkpoint_threshold_bytes: ckpt_bytes,
        encryption_key: key,
        ..DatabaseOptions::default()
    }
}

pub fn run(scenario: &str, engine: &str, db_path: &Path) -> WorkerResult {
    match (scenario, engine) {
        ("p1_large_join_groupby_spill", "dovetail") => large_join_groupby_dt(db_path),
        ("p1_large_join_groupby_spill", "sqlite") => large_join_groupby_sq(db_path),
        ("p1_s3fifo_scan_resistance", "dovetail") => s3fifo_scan_resistance_dt(db_path),
        ("p1_s3fifo_scan_resistance", "sqlite") => s3fifo_scan_resistance_sq(db_path),
        ("p1_multiprocess_locking", "dovetail") => multiprocess_locking_dt(db_path),
        ("p1_multiprocess_locking", "sqlite") => multiprocess_locking_sq(db_path),
        // #28 compares DovetailDB AEAD Encrypted vs DovetailDB Plaintext baseline (SQLite has no built-in AEAD)
        ("p1_encryption_aead", "dovetail") => encryption_aead_dt(db_path, true),
        ("p1_encryption_aead", "sqlite") => encryption_aead_dt(db_path, false),
        ("p1_gin_fts_churn", "dovetail") => gin_fts_churn_dt(db_path),
        ("p1_gin_fts_churn", "sqlite") => gin_fts_churn_sq(db_path),
        ("p1_steady_state_openloop", "dovetail") => steady_state_openloop_dt(db_path),
        ("p1_steady_state_openloop", "sqlite") => steady_state_openloop_sq(db_path),
        _ => panic!("unknown p1 scenario/engine: {}/{}", scenario, engine),
    }
}

// ============================================================================
// #25 Large JOIN + Multi-Key GROUP BY + Full 300K ORDER BY under 16 MiB Pool Cap
// ============================================================================

const P25_CUSTOMERS: i64 = 50_000;
const P25_ORDERS: i64 = 300_000;

fn large_join_groupby_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    {
        let db = Arc::new(Database::open(db_path, dt_opts(1024, false, 0, None)).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql(
            "CREATE TABLE customers (id BIGINT PRIMARY KEY, region BIGINT NOT NULL, tier TEXT NOT NULL)",
        )
        .unwrap();
        conn.execute_sql(
            "CREATE TABLE orders (id BIGINT PRIMARY KEY, cust_id BIGINT NOT NULL, amount BIGINT NOT NULL, note TEXT NOT NULL)",
        )
        .unwrap();

        let ins_c = db.prepare("INSERT INTO customers VALUES ($1, $2, $3)").unwrap();
        for base in (1..=P25_CUSTOMERS).step_by(4096) {
            let end = (base + 4095).min(P25_CUSTOMERS);
            conn.begin().unwrap();
            for id in base..=end {
                let reg = 1 + (id % 200);
                let tier = format!("T{}", (id / 200) % 10);
                conn.execute_prepared(&ins_c, &[Value::Int64(id), Value::Int64(reg), Value::Text(tier)])
                    .unwrap();
            }
            conn.commit().unwrap();
        }

        let ins_o = db.prepare("INSERT INTO orders VALUES ($1, $2, $3, $4)").unwrap();
        for base in (1..=P25_ORDERS).step_by(4096) {
            let end = (base + 4095).min(P25_ORDERS);
            conn.begin().unwrap();
            for id in base..=end {
                let cid = 1 + ((id * 17 + 13) % P25_CUSTOMERS);
                let amt = 10 + ((id * 37) % 1000);
                let note = format!("ord_payload_{:07}_abcdefghij_klmnop", id);
                conn.execute_prepared(
                    &ins_o,
                    &[Value::Int64(id), Value::Int64(cid), Value::Int64(amt), Value::Text(note)],
                )
                .unwrap();
            }
            conn.commit().unwrap();
        }
        conn.execute_sql("ANALYZE").unwrap();
        db.checkpoint().unwrap();
    }

    // Reopen fresh with strict 16 MiB buffer pool cap
    let db = Database::open(db_path, dt_opts(1024, false, 0, None)).unwrap();

    let t0 = Instant::now();
    let q_join = db
        .execute_sql(
            "SELECT c.region, c.tier, COUNT(*) AS cnt, SUM(o.amount) AS total \
             FROM orders o \
             INNER JOIN customers c ON o.cust_id = c.id \
             GROUP BY c.region, c.tier \
             ORDER BY total DESC, c.region ASC",
        )
        .unwrap();
    let join_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(q_join.rows.len(), 2000);
    let mut sum_cnt = 0i64;
    let mut sum_tot = 0i64;
    for r in &q_join.rows {
        if let Value::Int64(c) = r[2] {
            sum_cnt += c;
        }
        if let Value::Int64(t) = r[3] {
            sum_tot += t;
        }
    }
    assert_eq!(sum_cnt, P25_ORDERS);

    let t1 = Instant::now();
    let q_sort = db
        .execute_sql(
            "SELECT id, amount, note FROM orders ORDER BY amount DESC, id ASC LIMIT 50 OFFSET 150000",
        )
        .unwrap();
    let sort_ms = t1.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(q_sort.rows.len(), 50);
    let mut sort_id_sum = 0i64;
    for r in &q_sort.rows {
        if let Value::Int64(id) = r[0] {
            sort_id_sum += id;
        }
    }

    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms: join_ms + sort_ms,
        aux_ms: sort_ms,
        ops: P25_ORDERS as u64,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "join+gb={:.1}ms sort300k={:.1}ms tot={} sid={}",
            join_ms, sort_ms, sum_tot, sort_id_sum
        ),
    }
}

fn large_join_groupby_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 16384, 0);
        api.exec_sql(
            db,
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, region INTEGER NOT NULL, tier TEXT NOT NULL);",
        );
        api.exec_sql(
            db,
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, cust_id INTEGER NOT NULL, amount INTEGER NOT NULL, note TEXT NOT NULL);",
        );
        let ins_c = api.prepare(db, "INSERT INTO customers VALUES (?1, ?2, ?3);");
        for base in (1..=P25_CUSTOMERS).step_by(4096) {
            let end = (base + 4095).min(P25_CUSTOMERS);
            api.exec_sql(db, "BEGIN;");
            for id in base..=end {
                let reg = 1 + (id % 200);
                let tier = format!("T{}", (id / 200) % 10);
                (api.bind_int64)(ins_c, 1, id);
                (api.bind_int64)(ins_c, 2, reg);
                (api.bind_text)(ins_c, 3, tier.as_ptr() as *const c_char, tier.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins_c), SQLITE_DONE);
                (api.reset)(ins_c);
            }
            api.exec_sql(db, "COMMIT;");
        }
        let ins_o = api.prepare(db, "INSERT INTO orders VALUES (?1, ?2, ?3, ?4);");
        for base in (1..=P25_ORDERS).step_by(4096) {
            let end = (base + 4095).min(P25_ORDERS);
            api.exec_sql(db, "BEGIN;");
            for id in base..=end {
                let cid = 1 + ((id * 17 + 13) % P25_CUSTOMERS);
                let amt = 10 + ((id * 37) % 1000);
                let note = format!("ord_payload_{:07}_abcdefghij_klmnop", id);
                (api.bind_int64)(ins_o, 1, id);
                (api.bind_int64)(ins_o, 2, cid);
                (api.bind_int64)(ins_o, 3, amt);
                (api.bind_text)(ins_o, 4, note.as_ptr() as *const c_char, note.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins_o), SQLITE_DONE);
                (api.reset)(ins_o);
            }
            api.exec_sql(db, "COMMIT;");
        }
        api.exec_sql(db, "ANALYZE;");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        (api.finalize)(ins_c);
        (api.finalize)(ins_o);
        (api.close)(db);

        // Reopen fresh with strict 16 MiB cache cap
        let db2 = api.open_wal(&db_path.to_string_lossy(), false, 16384, 0);
        let t0 = Instant::now();
        let q1 = api.prepare(
            db2,
            "SELECT c.region, c.tier, COUNT(*) AS cnt, SUM(o.amount) AS total \
             FROM orders o \
             INNER JOIN customers c ON o.cust_id = c.id \
             GROUP BY c.region, c.tier \
             ORDER BY total DESC, c.region ASC;",
        );
        let mut groups = 0usize;
        let mut sum_cnt = 0i64;
        let mut sum_tot = 0i64;
        while (api.step)(q1) == SQLITE_ROW {
            groups += 1;
            sum_cnt += (api.column_int64)(q1, 2);
            sum_tot += (api.column_int64)(q1, 3);
        }
        let join_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(groups, 2000);
        assert_eq!(sum_cnt, P25_ORDERS);
        (api.finalize)(q1);

        let t1 = Instant::now();
        let q2 = api.prepare(
            db2,
            "SELECT id, amount, note FROM orders ORDER BY amount DESC, id ASC LIMIT 50 OFFSET 150000;",
        );
        let mut rows_out = 0usize;
        let mut sort_id_sum = 0i64;
        while (api.step)(q2) == SQLITE_ROW {
            rows_out += 1;
            sort_id_sum += (api.column_int64)(q2, 0);
        }
        let sort_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(rows_out, 50);
        (api.finalize)(q2);

        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        api.verify_integrity_ok(db2);
        (api.close)(db2);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms: join_ms + sort_ms,
            aux_ms: sort_ms,
            ops: P25_ORDERS as u64,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!(
                "join+gb={:.1}ms sort300k={:.1}ms tot={} sid={}",
                join_ms, sort_ms, sum_tot, sort_id_sum
            ),
        }
    }
}

// ============================================================================
// #26 S3-FIFO Scan Pollution Resistance & Working-Set Shift (Phases A..E, 16 MiB Pool)
// ============================================================================

const P26_HOT_ROWS: i64 = 12_000;   // ~8 MiB hot working set (fits inside 16 MiB pool)
const P26_COLD_ROWS: i64 = 80_000;  // ~128 MiB cold table (8x larger than 16 MiB pool -> flushes naive LRU!)

/// Generates an incompressible ASCII payload of exact length `target_len` using xorshift64
/// so LZ4 row compression cannot shrink `cold_scan` below the 16 MiB buffer pool!
fn make_incompressible_pad(salt: u64, id: i64, target_len: usize) -> String {
    const ALPH: &[u8; 64] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-_";
    let mut s = Vec::with_capacity(target_len);
    let mut rng = Rng64::new(salt ^ ((id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)));
    while s.len() < target_len {
        let mut x = rng.next_u64();
        for _ in 0..10 {
            if s.len() >= target_len {
                break;
            }
            s.push(ALPH[(x & 63) as usize]);
            x >>= 6;
        }
    }
    String::from_utf8(s).unwrap()
}

fn s3fifo_scan_resistance_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    // Setup phase (large pool for fast loading, then checkpoint + reopen under strict 16 MiB cap!)
    {
        let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0, None)).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE hot_a (id BIGINT PRIMARY KEY, val BIGINT NOT NULL, pad TEXT NOT NULL)")
            .unwrap();
        conn.execute_sql("CREATE TABLE hot_b (id BIGINT PRIMARY KEY, val BIGINT NOT NULL, pad TEXT NOT NULL)")
            .unwrap();
        conn.execute_sql("CREATE TABLE cold_scan (id BIGINT PRIMARY KEY, val BIGINT NOT NULL, pad TEXT NOT NULL)")
            .unwrap();

        let ins_a = db.prepare("INSERT INTO hot_a VALUES ($1, $2, $3)").unwrap();
        let ins_b = db.prepare("INSERT INTO hot_b VALUES ($1, $2, $3)").unwrap();
        let ins_c = db.prepare("INSERT INTO cold_scan VALUES ($1, $2, $3)").unwrap();

        for base in (1..=P26_HOT_ROWS).step_by(2000) {
            let end = (base + 1999).min(P26_HOT_ROWS);
            conn.begin().unwrap();
            for id in base..=end {
                conn.execute_prepared(
                    &ins_a,
                    &[Value::Int64(id), Value::Int64(id * 3), Value::Text(make_incompressible_pad(0xAAA1, id, 620))],
                )
                .unwrap();
                conn.execute_prepared(
                    &ins_b,
                    &[Value::Int64(id), Value::Int64(id * 5), Value::Text(make_incompressible_pad(0xBBB2, id, 620))],
                )
                .unwrap();
            }
            conn.commit().unwrap();
        }
        for base in (1..=P26_COLD_ROWS).step_by(2000) {
            let end = (base + 1999).min(P26_COLD_ROWS);
            conn.begin().unwrap();
            for id in base..=end {
                conn.execute_prepared(
                    &ins_c,
                    &[Value::Int64(id), Value::Int64(id), Value::Text(make_incompressible_pad(0xCCC3, id, 1550))],
                )
                .unwrap();
            }
            conn.commit().unwrap();
        }
        db.checkpoint().unwrap();
    }

    // Reopen under strict 16 MiB pool (1024 x 16 KiB pages)
    let db = Arc::new(Database::open(db_path, dt_opts(1024, false, 0, None)).unwrap());
    let mut conn = Connection::new(db.clone());
    let sel_a = db.prepare("SELECT val FROM hot_a WHERE id = $1").unwrap();
    let sel_b = db.prepare("SELECT val FROM hot_b WHERE id = $1").unwrap();
    let mut rng = Rng64::new(0x53F1_F000);

    // Phase A: Warmup Hot A (30,000 random reads -> promotes Hot A into S3-FIFO Main queue)
    for _ in 0..30_000 {
        let k = 1 + (rng.range_u64(P26_HOT_ROWS as u64) as i64);
        let r = conn.execute_prepared(&sel_a, &[Value::Int64(k)]).unwrap();
        assert_eq!(r.rows.len(), 1);
    }

    // Phase B: Measure Baseline Hot A (20,000 reads)
    let st_b0 = db.io_stats().2;
    let tb = Instant::now();
    let mut sum_a = 0i64;
    for _ in 0..20_000 {
        let k = 1 + (rng.range_u64(P26_HOT_ROWS as u64) as i64);
        let r = conn.execute_prepared(&sel_a, &[Value::Int64(k)]).unwrap();
        if let Value::Int64(v) = r.rows[0][0] {
            sum_a += v;
        }
    }
    let phase_b_ms = tb.elapsed().as_secs_f64() * 1000.0;
    let st_b1 = db.io_stats().2;
    let dh_b = st_b1.hits.saturating_sub(st_b0.hits);
    let dm_b = st_b1.misses.saturating_sub(st_b0.misses);
    let hit_b = if dh_b + dm_b > 0 { 100.0 * dh_b as f64 / (dh_b + dm_b) as f64 } else { 100.0 };

    // Phase C: Polluting Sequential Scan over 128 MiB `cold_scan` (8x buffer pool!)
    let tc = Instant::now();
    let rc = conn
        .execute_sql("SELECT COUNT(*), SUM(val) FROM cold_scan")
        .unwrap();
    let phase_c_ms = tc.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(rc.rows[0][0], Value::Int64(P26_COLD_ROWS));
    assert_eq!(rc.rows[0][1], Value::Int64(P26_COLD_ROWS * (P26_COLD_ROWS + 1) / 2));

    // Phase D: Post-Scan Hot A (Scan Resistance test! S3-FIFO retains Hot A in Main!)
    let st_d0 = db.io_stats().2;
    let td = Instant::now();
    for _ in 0..20_000 {
        let k = 1 + (rng.range_u64(P26_HOT_ROWS as u64) as i64);
        let r = conn.execute_prepared(&sel_a, &[Value::Int64(k)]).unwrap();
        if let Value::Int64(v) = r.rows[0][0] {
            sum_a += v;
        }
    }
    let phase_d_ms = td.elapsed().as_secs_f64() * 1000.0;
    let st_d1 = db.io_stats().2;
    let dh_d = st_d1.hits.saturating_sub(st_d0.hits);
    let dm_d = st_d1.misses.saturating_sub(st_d0.misses);
    let hit_d = if dh_d + dm_d > 0 { 100.0 * dh_d as f64 / (dh_d + dm_d) as f64 } else { 100.0 };

    // Phase E: Working-Set Shift to Hot B (30K warmup + 20K timed)
    for _ in 0..30_000 {
        let k = 1 + (rng.range_u64(P26_HOT_ROWS as u64) as i64);
        let r = conn.execute_prepared(&sel_b, &[Value::Int64(k)]).unwrap();
        assert_eq!(r.rows.len(), 1);
    }
    let st_e0 = db.io_stats().2;
    let te = Instant::now();
    let mut sum_b = 0i64;
    for _ in 0..20_000 {
        let k = 1 + (rng.range_u64(P26_HOT_ROWS as u64) as i64);
        let r = conn.execute_prepared(&sel_b, &[Value::Int64(k)]).unwrap();
        if let Value::Int64(v) = r.rows[0][0] {
            sum_b += v;
        }
    }
    let phase_e_ms = te.elapsed().as_secs_f64() * 1000.0;
    let st_e1 = db.io_stats().2;
    let dh_e = st_e1.hits.saturating_sub(st_e0.hits);
    let dm_e = st_e1.misses.saturating_sub(st_e0.misses);
    let hit_e = if dh_e + dm_e > 0 { 100.0 * dh_e as f64 / (dh_e + dm_e) as f64 } else { 100.0 };

    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(conn);
    drop(db);
    cleanup_db(db_path);

    let _ = (sum_a, sum_b);
    WorkerResult {
        elapsed_ms: phase_b_ms + phase_c_ms + phase_d_ms + phase_e_ms,
        aux_ms: phase_d_ms,
        ops: 60_000 + P26_COLD_ROWS as u64,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "hotA={:.1}ms({:.0}%) scan={:.1}ms postScanA={:.1}ms({:.0}%) hotB={:.1}ms({:.0}%)",
            phase_b_ms, hit_b, phase_c_ms, phase_d_ms, hit_d, phase_e_ms, hit_e
        ),
    }
}

fn s3fifo_scan_resistance_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(db, "CREATE TABLE hot_a (id INTEGER PRIMARY KEY, val INTEGER NOT NULL, pad TEXT NOT NULL);");
        api.exec_sql(db, "CREATE TABLE hot_b (id INTEGER PRIMARY KEY, val INTEGER NOT NULL, pad TEXT NOT NULL);");
        api.exec_sql(db, "CREATE TABLE cold_scan (id INTEGER PRIMARY KEY, val INTEGER NOT NULL, pad TEXT NOT NULL);");

        let ins_a = api.prepare(db, "INSERT INTO hot_a VALUES (?1, ?2, ?3);");
        let ins_b = api.prepare(db, "INSERT INTO hot_b VALUES (?1, ?2, ?3);");
        let ins_c = api.prepare(db, "INSERT INTO cold_scan VALUES (?1, ?2, ?3);");
        for base in (1..=P26_HOT_ROWS).step_by(2000) {
            let end = (base + 1999).min(P26_HOT_ROWS);
            api.exec_sql(db, "BEGIN;");
            for id in base..=end {
                let pa = make_incompressible_pad(0xAAA1, id, 620);
                (api.bind_int64)(ins_a, 1, id);
                (api.bind_int64)(ins_a, 2, id * 3);
                (api.bind_text)(ins_a, 3, pa.as_ptr() as *const c_char, pa.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins_a), SQLITE_DONE);
                (api.reset)(ins_a);

                let pb = make_incompressible_pad(0xBBB2, id, 620);
                (api.bind_int64)(ins_b, 1, id);
                (api.bind_int64)(ins_b, 2, id * 5);
                (api.bind_text)(ins_b, 3, pb.as_ptr() as *const c_char, pb.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins_b), SQLITE_DONE);
                (api.reset)(ins_b);
            }
            api.exec_sql(db, "COMMIT;");
        }
        for base in (1..=P26_COLD_ROWS).step_by(2000) {
            let end = (base + 1999).min(P26_COLD_ROWS);
            api.exec_sql(db, "BEGIN;");
            for id in base..=end {
                let pc = make_incompressible_pad(0xCCC3, id, 1550);
                (api.bind_int64)(ins_c, 1, id);
                (api.bind_int64)(ins_c, 2, id);
                (api.bind_text)(ins_c, 3, pc.as_ptr() as *const c_char, pc.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins_c), SQLITE_DONE);
                (api.reset)(ins_c);
            }
            api.exec_sql(db, "COMMIT;");
        }
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        (api.finalize)(ins_a);
        (api.finalize)(ins_b);
        (api.finalize)(ins_c);
        (api.close)(db);

        // Reopen with strict 16 MiB cache cap (LRU)
        let db2 = api.open_wal(&db_path.to_string_lossy(), false, 16384, 0);
        let sel_a = api.prepare(db2, "SELECT val FROM hot_a WHERE id = ?1;");
        let sel_b = api.prepare(db2, "SELECT val FROM hot_b WHERE id = ?1;");
        let mut rng = Rng64::new(0x53F1_F000);

        for _ in 0..30_000 {
            let k = 1 + (rng.range_u64(P26_HOT_ROWS as u64) as i64);
            (api.bind_int64)(sel_a, 1, k);
            assert_eq!((api.step)(sel_a), SQLITE_ROW);
            (api.reset)(sel_a);
        }

        let tb = Instant::now();
        let mut sum_a = 0i64;
        for _ in 0..20_000 {
            let k = 1 + (rng.range_u64(P26_HOT_ROWS as u64) as i64);
            (api.bind_int64)(sel_a, 1, k);
            assert_eq!((api.step)(sel_a), SQLITE_ROW);
            sum_a += (api.column_int64)(sel_a, 0);
            (api.reset)(sel_a);
        }
        let phase_b_ms = tb.elapsed().as_secs_f64() * 1000.0;

        let tc = Instant::now();
        let qc = api.prepare(db2, "SELECT COUNT(*), SUM(val) FROM cold_scan;");
        assert_eq!((api.step)(qc), SQLITE_ROW);
        assert_eq!((api.column_int64)(qc, 0), P26_COLD_ROWS);
        assert_eq!((api.column_int64)(qc, 1), P26_COLD_ROWS * (P26_COLD_ROWS + 1) / 2);
        (api.finalize)(qc);
        let phase_c_ms = tc.elapsed().as_secs_f64() * 1000.0;

        let td = Instant::now();
        for _ in 0..20_000 {
            let k = 1 + (rng.range_u64(P26_HOT_ROWS as u64) as i64);
            (api.bind_int64)(sel_a, 1, k);
            assert_eq!((api.step)(sel_a), SQLITE_ROW);
            sum_a += (api.column_int64)(sel_a, 0);
            (api.reset)(sel_a);
        }
        let phase_d_ms = td.elapsed().as_secs_f64() * 1000.0;

        for _ in 0..30_000 {
            let k = 1 + (rng.range_u64(P26_HOT_ROWS as u64) as i64);
            (api.bind_int64)(sel_b, 1, k);
            assert_eq!((api.step)(sel_b), SQLITE_ROW);
            (api.reset)(sel_b);
        }
        let te = Instant::now();
        let mut sum_b = 0i64;
        for _ in 0..20_000 {
            let k = 1 + (rng.range_u64(P26_HOT_ROWS as u64) as i64);
            (api.bind_int64)(sel_b, 1, k);
            assert_eq!((api.step)(sel_b), SQLITE_ROW);
            sum_b += (api.column_int64)(sel_b, 0);
            (api.reset)(sel_b);
        }
        let phase_e_ms = te.elapsed().as_secs_f64() * 1000.0;

        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        api.verify_integrity_ok(db2);
        (api.finalize)(sel_a);
        (api.finalize)(sel_b);
        (api.close)(db2);
        cleanup_db(db_path);

        let _ = (sum_a, sum_b);
        WorkerResult {
            elapsed_ms: phase_b_ms + phase_c_ms + phase_d_ms + phase_e_ms,
            aux_ms: phase_d_ms,
            ops: 60_000 + P26_COLD_ROWS as u64,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!(
                "hotA={:.1}ms scan={:.1}ms postScanA={:.1}ms hotB={:.1}ms",
                phase_b_ms, phase_c_ms, phase_d_ms, phase_e_ms
            ),
        }
    }
}

// ============================================================================
// #27 Multi-Process Locking & Crash-Exit Lock Release
// ============================================================================

/// Child process entrypoint invoked via `--lock-holder <dovetail|sqlite> <db_path>`.
pub fn run_lock_holder(engine: &str, db_path: &Path) {
    let mut stdout = std::io::stdout();
    match engine {
        "dovetail" => {
            let db = Arc::new(Database::open(db_path, dt_opts(512, true, 0, None)).unwrap());
            let mut conn = Connection::new(db.clone());
            conn.execute_sql("CREATE TABLE mp (id BIGINT PRIMARY KEY, src TEXT NOT NULL)")
                .unwrap();
            let ins = db.prepare("INSERT INTO mp VALUES ($1, $2)").unwrap();
            conn.begin().unwrap();
            for i in 1..=100i64 {
                conn.execute_prepared(&ins, &[Value::Int64(i), Value::Text("child".into())])
                    .unwrap();
            }
            conn.commit().unwrap();
            writeln!(stdout, "HELD").unwrap();
            stdout.flush().unwrap();
            // Hold exclusive OS lock until parent kills this process!
            loop {
                std::thread::sleep(Duration::from_secs(10));
            }
        }
        "sqlite" => {
            let api = SqliteApi::load_default().expect("sqlite3 library not found");
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), true, 8192, 0);
                api.exec_sql(db, "CREATE TABLE mp (id INTEGER PRIMARY KEY, src TEXT NOT NULL);");
                let ins = api.prepare(db, "INSERT INTO mp VALUES (?1, ?2);");
                api.exec_sql(db, "BEGIN IMMEDIATE;");
                for i in 1..=100i64 {
                    (api.bind_int64)(ins, 1, i);
                    (api.bind_text)(ins, 2, b"child".as_ptr() as *const c_char, 5, SQLITE_TRANSIENT);
                    assert_eq!((api.step)(ins), SQLITE_DONE);
                    (api.reset)(ins);
                }
                api.exec_sql(db, "COMMIT;");
                // Hold active write lock across process boundary!
                api.exec_sql(db, "BEGIN IMMEDIATE;");
                (api.bind_int64)(ins, 1, 999_999);
                (api.bind_text)(ins, 2, b"uncommitted".as_ptr() as *const c_char, 11, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins), SQLITE_DONE);
                (api.reset)(ins);
                writeln!(stdout, "HELD").unwrap();
                stdout.flush().unwrap();
                loop {
                    std::thread::sleep(Duration::from_secs(10));
                }
            }
        }
        other => panic!("unknown lock-holder engine: {}", other),
    }
}

fn spawn_lock_holder(engine: &str, db_path: &Path) -> std::process::Child {
    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(exe)
        .arg("--lock-holder")
        .arg(engine)
        .arg(db_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn lock-holder");
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "HELD", "lock-holder failed to signal HELD for {}", engine);
    child
}

fn multiprocess_locking_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let mut child = spawn_lock_holder("dovetail", db_path);

    // 1. Verify second process open is deterministically blocked while holder is alive
    let t_blk = Instant::now();
    let open_res = Database::open(db_path, dt_opts(512, true, 0, None));
    let blk_ms = t_blk.elapsed().as_secs_f64() * 1000.0;
    assert!(
        open_res.is_err(),
        "DovetailDB second process should be deterministically blocked by exclusive .lock!"
    );

    // 2. Hard-kill holder process and verify OS immediately releases .lock + recovery + write succeeds
    let _ = child.kill();
    let _ = child.wait();

    let t_rec = Instant::now();
    let db = Arc::new(Database::open(db_path, dt_opts(512, true, 0, None)).unwrap());
    let mut conn = Connection::new(db.clone());
    let ins = db.prepare("INSERT INTO mp VALUES ($1, $2)").unwrap();
    conn.begin().unwrap();
    for i in 101..=200i64 {
        conn.execute_prepared(&ins, &[Value::Int64(i), Value::Text("parent".into())])
            .unwrap();
    }
    conn.commit().unwrap();
    let rec_ms = t_rec.elapsed().as_secs_f64() * 1000.0;

    let cnt = conn.execute_sql("SELECT COUNT(*) FROM mp").unwrap();
    assert_eq!(cnt.rows[0][0], Value::Int64(200));
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    drop(conn);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms: blk_ms + rec_ms,
        aux_ms: rec_ms,
        ops: 200,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "excl_lock_block={:.2}ms kill_reopen+100ins={:.1}ms rows=200 integrity=OK",
            blk_ms, rec_ms
        ),
    }
}

fn multiprocess_locking_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let mut child = spawn_lock_holder("sqlite", db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");

    unsafe {
        // 1. Verify second process writer is deterministically blocked with SQLITE_BUSY
        let db_probe = api.open_wal(&db_path.to_string_lossy(), true, 8192, 0);
        (api.busy_timeout)(db_probe, 0); // immediate fail-fast check matching DovetailDB
        let t_blk = Instant::now();
        let rc = api.exec_sql_rc(db_probe, "BEGIN IMMEDIATE;");
        let blk_ms = t_blk.elapsed().as_secs_f64() * 1000.0;
        assert!(
            rc == SQLITE_BUSY || rc == SQLITE_LOCKED,
            "SQLite second process writer should fail with BUSY/LOCKED (got {})",
            rc
        );
        (api.close)(db_probe);

        // 2. Hard-kill holder process and verify OS releases lock + uncommitted row 999999 rolled back + parent writes 100 rows
        let _ = child.kill();
        let _ = child.wait();

        let t_rec = Instant::now();
        let db = api.open_wal(&db_path.to_string_lossy(), true, 8192, 0);
        let ins = api.prepare(db, "INSERT INTO mp VALUES (?1, ?2);");
        api.exec_sql(db, "BEGIN IMMEDIATE;");
        for i in 101..=200i64 {
            (api.bind_int64)(ins, 1, i);
            (api.bind_text)(ins, 2, b"parent".as_ptr() as *const c_char, 6, SQLITE_TRANSIENT);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(db, "COMMIT;");
        let rec_ms = t_rec.elapsed().as_secs_f64() * 1000.0;

        let q = api.prepare(db, "SELECT COUNT(*) FROM mp;");
        assert_eq!((api.step)(q), SQLITE_ROW);
        assert_eq!((api.column_int64)(q, 0), 200);
        (api.finalize)(q);
        (api.finalize)(ins);
        api.verify_integrity_ok(db);
        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.close)(db);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms: blk_ms + rec_ms,
            aux_ms: rec_ms,
            ops: 200,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!(
                "writer_busy_block={:.2}ms kill_reopen+100ins={:.1}ms rows=200 integrity=OK",
                blk_ms, rec_ms
            ),
        }
    }
}

// ============================================================================
// #28 ChaCha20-Poly1305 AEAD Encryption Overhead & Cryptographic Verification
// ============================================================================

const AEAD_ROWS: i64 = 50_000;
const AEAD_SECRET_MARKER: &str = "TOP_SECRET_MARKER_998877_DOVETAIL";

fn encryption_aead_dt(db_path: &Path, encrypted: bool) -> WorkerResult {
    cleanup_db(db_path);
    let key: Option<[u8; 32]> = if encrypted {
        Some([0x5Au8; 32])
    } else {
        None
    };

    let t_total = Instant::now();
    // 1. Bulk load 50,000 rows + checkpoint
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0, key)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql("CREATE TABLE vault (id BIGINT PRIMARY KEY, amt BIGINT NOT NULL, secret TEXT NOT NULL)")
        .unwrap();
    let ins = db.prepare("INSERT INTO vault VALUES ($1, $2, $3)").unwrap();
    let t_load = Instant::now();
    for base in (1..=AEAD_ROWS).step_by(4096) {
        let end = (base + 4095).min(AEAD_ROWS);
        conn.begin().unwrap();
        for id in base..=end {
            conn.execute_prepared(
                &ins,
                &[
                    Value::Int64(id),
                    Value::Int64(id * 11),
                    Value::Text(format!("{}_{:07}", AEAD_SECRET_MARKER, id)),
                ],
            )
            .unwrap();
        }
        conn.commit().unwrap();
    }
    db.checkpoint().unwrap();
    let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;
    drop(conn);
    drop(db);

    // 2. Cold-pool reopen + 10,000 random PK reads + 100 durable WAL+FULL commits
    let db2 = Arc::new(Database::open(db_path, dt_opts(1024, true, 0, key)).unwrap());
    let mut conn2 = Connection::new(db2.clone());
    let sel = db2.prepare("SELECT amt, secret FROM vault WHERE id = $1").unwrap();
    let mut rng = Rng64::new(0xAEAD_2026);
    let t_rd = Instant::now();
    let mut sum = 0i64;
    for _ in 0..10_000 {
        let k = 1 + (rng.range_u64(AEAD_ROWS as u64) as i64);
        let r = conn2.execute_prepared(&sel, &[Value::Int64(k)]).unwrap();
        assert_eq!(r.rows.len(), 1);
        if let Value::Int64(a) = r.rows[0][0] {
            sum += a;
        }
    }
    let read_ms = t_rd.elapsed().as_secs_f64() * 1000.0;

    let ins2 = db2.prepare("INSERT INTO vault VALUES ($1, $2, $3)").unwrap();
    let mut commit_lats = Vec::with_capacity(100);
    for i in 1..=100i64 {
        let id = AEAD_ROWS + i;
        let tc = Instant::now();
        conn2.begin().unwrap();
        conn2
            .execute_prepared(
                &ins2,
                &[Value::Int64(id), Value::Int64(id * 11), Value::Text(format!("{}_wal_{}", AEAD_SECRET_MARKER, i))],
            )
            .unwrap();
        conn2.commit().unwrap();
        commit_lats.push(tc.elapsed().as_secs_f64() * 1000.0);
    }
    let (p50, p95, p99) = percentiles_ms(&mut commit_lats);
    db2.checkpoint().unwrap();
    let elapsed_ms = t_total.elapsed().as_secs_f64() * 1000.0;
    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    assert_eq!(db2.verify_integrity(false), vec!["ok".to_string()]);
    drop(conn2);
    drop(db2);

    // 3. Cryptographic security proofs (only when encrypted == true)
    let sec_note = if encrypted {
        // Proof A: Zero plaintext leakage in `.dtdb` and `.dtwal`
        let raw_db = std::fs::read(db_path).unwrap();
        let needle = AEAD_SECRET_MARKER.as_bytes();
        let leaked_db = raw_db.windows(needle.len()).any(|w| w == needle);
        assert!(!leaked_db, "CRITICAL: Plaintext secret leaked into encrypted .dtdb!");
        let wal_p = format!("{}.dtwal", db_path.display());
        if let Ok(raw_wal) = std::fs::read(&wal_p) {
            let leaked_wal = raw_wal.windows(needle.len()).any(|w| w == needle);
            assert!(!leaked_wal, "CRITICAL: Plaintext secret leaked into encrypted .dtwal!");
        }

        // Proof B: Wrong key MUST be rejected
        let wrong_key = Some([0xA5u8; 32]);
        assert!(
            Database::open(db_path, dt_opts(512, false, 0, wrong_key)).is_err(),
            "CRITICAL: Encrypted DB accepted wrong 256-bit key!"
        );

        // Proof C: 1-bit tamper in data page MUST be rejected by Poly1305 AEAD tag
        let tamper_copy = db_path.with_extension("tamper_dtdb");
        cleanup_db(&tamper_copy);
        let mut tampered = raw_db.clone();
        // Flip 1 bit in page 2 payload (page 0 = 16384B, each enc page = 16412B)
        if tampered.len() > 16384 + 16412 + 200 {
            tampered[16384 + 16412 + 128] ^= 0x01;
        }
        std::fs::write(&tamper_copy, &tampered).unwrap();
        let tamper_rejected = match Database::open(&tamper_copy, dt_opts(512, false, 0, key)) {
            Err(_) => true,
            Ok(tdb) => {
                let scan_err = tdb.execute_sql("SELECT COUNT(*) FROM vault").is_err();
                drop(tdb);
                scan_err
            }
        };
        cleanup_db(&tamper_copy);
        assert!(tamper_rejected, "CRITICAL: 1-bit page tamper was NOT rejected by Poly1305 AEAD!");

        // Proof D: Swapping two valid encrypted pages (page 2 <-> page 3) MUST be rejected via page_id AAD binding!
        let swap_copy = db_path.with_extension("swap_dtdb");
        cleanup_db(&swap_copy);
        let enc_frame = 12 + 16384 + 16; // ENCRYPTED_PAGE_DISK_SIZE = 16412
        let p2_off = 16384 + enc_frame;
        let p3_off = 16384 + 2 * enc_frame;
        assert!(raw_db.len() >= p3_off + enc_frame, "encrypted DB too small for page-swap proof");
        let mut swapped = raw_db;
        let (left, right) = swapped.split_at_mut(p3_off);
        left[p2_off..p2_off + enc_frame].swap_with_slice(&mut right[0..enc_frame]);
        std::fs::write(&swap_copy, &swapped).unwrap();
        let swap_rejected = match Database::open(&swap_copy, dt_opts(512, false, 0, key)) {
            Err(_) => true,
            Ok(sdb) => {
                let scan_err = sdb.execute_sql("SELECT COUNT(*) FROM vault").is_err();
                drop(sdb);
                scan_err
            }
        };
        cleanup_db(&swap_copy);
        assert!(swap_rejected, "CRITICAL: Encrypted page-swap relocation was NOT rejected!");

        "AEAD:leak=0 wrong_key=REJ tamper=REJ swap=REJ"
    } else {
        "DT-Plaintext baseline (SQLite has no built-in AEAD)"
    };

    cleanup_db(db_path);
    let _ = sum;
    WorkerResult {
        elapsed_ms,
        aux_ms: read_ms,
        ops: (AEAD_ROWS + 10_100) as u64,
        p50_ms: p50,
        p95_ms: p95,
        p99_ms: p99,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "load={:.1}ms rd10k={:.1}ms p99={:.2}ms disk={:.1}M | {}",
            load_ms,
            read_ms,
            p99,
            mib_u64(disk),
            sec_note
        ),
    }
}

// ============================================================================
// #29 GIN & FTS Churn Maintenance (15K Load -> 5K Update -> 5K Delete -> Query + VACUUM)
// ============================================================================

const CHURN_DOCS: i64 = 15_000;

fn make_churn_doc(id: i64, updated: bool) -> (String, String) {
    let city = if updated {
        match id % 4 {
            0 => "Istanbul",
            1 => "Ankara",
            2 => "Izmir",
            _ => "Bursa",
        }
    } else {
        match id % 5 {
            0 => "Istanbul",
            1 => "Ankara",
            2 => "Izmir",
            3 => "Antalya",
            _ => "Trabzon",
        }
    };
    let tier = if updated {
        if id % 3 == 0 { "vip" } else { "std" }
    } else if id % 4 == 0 {
        "vip"
    } else {
        "free"
    };
    let meta = format!(
        r#"{{"city":"{}","tier":"{}","ver":{},"tags":["db","{}"]}}"#,
        city,
        tier,
        if updated { 2 } else { 1 },
        if updated { "migrated" } else { "initial" }
    );
    let body = if updated {
        if id % 10 == 0 {
            format!("dovetail istanbul benchmark engine updated storage record {} fast query", id)
        } else {
            format!("updated telemetry log entry {} cloud cluster metrics ok", id)
        }
    } else if id % 12 == 0 {
        format!("dovetail istanbul benchmark initial index document {} storage wal", id)
    } else {
        format!("initial application event {} routine audit payload", id)
    };
    (meta, body)
}

fn gin_fts_churn_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0, None)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql(
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, meta JSONB NOT NULL, body TEXT NOT NULL)",
    )
    .unwrap();
    conn.execute_sql("CREATE INDEX idx_docs_meta ON docs USING GIN (meta)")
        .unwrap();
    conn.execute_sql("CREATE INDEX idx_docs_body ON docs USING FTS (body)")
        .unwrap();

    let ins = db.prepare("INSERT INTO docs VALUES ($1, $2, $3)").unwrap();
    let upd = db
        .prepare("UPDATE docs SET meta = $1, body = $2 WHERE id = $3")
        .unwrap();

    let t0 = Instant::now();
    // 1. Load 15,000 docs (live GIN + FTS index population)
    for base in (1..=CHURN_DOCS).step_by(1000) {
        let end = (base + 999).min(CHURN_DOCS);
        conn.begin().unwrap();
        for id in base..=end {
            let (m, b) = make_churn_doc(id, false);
            conn.execute_prepared(&ins, &[Value::Int64(id), Value::Text(m), Value::Text(b)])
                .unwrap();
        }
        conn.commit().unwrap();
    }

    // 2. Update 5,000 docs (id 1..=5000) -> exercises GIN & FTS unindex + reindex!
    for base in (1..=5_000i64).step_by(500) {
        let end = (base + 499).min(5_000);
        conn.begin().unwrap();
        for id in base..=end {
            let (m, b) = make_churn_doc(id, true);
            conn.execute_prepared(&upd, &[Value::Text(m), Value::Text(b), Value::Int64(id)])
                .unwrap();
        }
        conn.commit().unwrap();
    }

    // 3. Delete 5,000 docs (id 10001..=15000) -> exercises GIN & FTS posting cleanup!
    conn.begin().unwrap();
    conn.execute_sql("DELETE FROM docs WHERE id > 10000").unwrap();
    conn.commit().unwrap();
    db.checkpoint().unwrap();
    let pre_vac_disk = total_db_disk_bytes(db_path);

    // 4. Query both GIN & FTS after churn + verify zero stale/deleted hits!
    let tq = Instant::now();
    let gin_res = conn
        .execute_sql(r#"SELECT id FROM docs WHERE meta @> '{"city":"Istanbul","tier":"vip"}'"#)
        .unwrap();
    let fts_res = conn
        .execute_sql(
            "SELECT id, fts_rank(body, 'istanbul benchmark') AS s FROM docs \
             WHERE body @@ 'istanbul benchmark' \
             ORDER BY fts_rank(body, 'istanbul benchmark') DESC, id ASC LIMIT 20",
        )
        .unwrap();
    let query_ms = tq.elapsed().as_secs_f64() * 1000.0;

    // Ground-truth check: updated 1..=5000 (city=Istanbul when id%4==0, tier=vip when id%3==0 -> id%12==0 -> 416)
    // + untouched 5001..=10000 (city=Istanbul when id%5==0, tier=vip when id%4==0 -> id%20==0 -> 250) = 666!
    assert_eq!(gin_res.rows.len(), 666, "GIN post-churn count mismatch!");
    for r in &gin_res.rows {
        let Value::Int64(id) = r[0] else { panic!("bad id") };
        assert!(id <= 10_000, "GIN returned deleted doc id={}!", id);
    }
    assert_eq!(fts_res.rows.len(), 20, "FTS post-churn top-20 count mismatch!");
    for r in &fts_res.rows {
        let Value::Int64(id) = r[0] else { panic!("bad id") };
        assert!(id <= 10_000, "FTS returned deleted doc id={}!", id);
    }

    // 5. VACUUM & deep integrity check
    let tv = Instant::now();
    conn.execute_sql("VACUUM").unwrap();
    let vac_ms = tv.elapsed().as_secs_f64() * 1000.0;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let post_vac_disk = total_db_disk_bytes(db_path);
    let (live, peak, _) = current_process_memory();
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(conn);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms: query_ms,
        ops: (CHURN_DOCS + 10_000) as u64,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: post_vac_disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "q={:.2}ms gin=666 fts=20 vac={:.1}ms disk:{:.1}M->{:.1}M",
            query_ms,
            vac_ms,
            mib_u64(pre_vac_disk),
            mib_u64(post_vac_disk)
        ),
    }
}

fn gin_fts_churn_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(
            db,
            "CREATE TABLE docs (id INTEGER PRIMARY KEY, meta BLOB NOT NULL, body TEXT NOT NULL);",
        );
        api.exec_sql(
            db,
            "CREATE VIRTUAL TABLE docs_fts USING fts5(body, content='docs', content_rowid='id');",
        );
        api.exec_sql(
            db,
            "CREATE TRIGGER docs_ai AFTER INSERT ON docs BEGIN \
               INSERT INTO docs_fts(rowid, body) VALUES (new.id, new.body); \
             END; \
             CREATE TRIGGER docs_ad AFTER DELETE ON docs BEGIN \
               INSERT INTO docs_fts(docs_fts, rowid, body) VALUES ('delete', old.id, old.body); \
             END; \
             CREATE TRIGGER docs_au AFTER UPDATE ON docs BEGIN \
               INSERT INTO docs_fts(docs_fts, rowid, body) VALUES ('delete', old.id, old.body); \
               INSERT INTO docs_fts(rowid, body) VALUES (new.id, new.body); \
             END;",
        );

        let ins = api.prepare(db, "INSERT INTO docs VALUES (?1, jsonb(?2), ?3);");
        let upd = api.prepare(db, "UPDATE docs SET meta = jsonb(?1), body = ?2 WHERE id = ?3;");

        let t0 = Instant::now();
        for base in (1..=CHURN_DOCS).step_by(1000) {
            let end = (base + 999).min(CHURN_DOCS);
            api.exec_sql(db, "BEGIN;");
            for id in base..=end {
                let (m, b) = make_churn_doc(id, false);
                (api.bind_int64)(ins, 1, id);
                (api.bind_text)(ins, 2, m.as_ptr() as *const c_char, m.len() as c_int, SQLITE_TRANSIENT);
                (api.bind_text)(ins, 3, b.as_ptr() as *const c_char, b.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins), SQLITE_DONE);
                (api.reset)(ins);
            }
            api.exec_sql(db, "COMMIT;");
        }

        for base in (1..=5_000i64).step_by(500) {
            let end = (base + 499).min(5_000);
            api.exec_sql(db, "BEGIN;");
            for id in base..=end {
                let (m, b) = make_churn_doc(id, true);
                (api.bind_text)(upd, 1, m.as_ptr() as *const c_char, m.len() as c_int, SQLITE_TRANSIENT);
                (api.bind_text)(upd, 2, b.as_ptr() as *const c_char, b.len() as c_int, SQLITE_TRANSIENT);
                (api.bind_int64)(upd, 3, id);
                assert_eq!((api.step)(upd), SQLITE_DONE);
                (api.reset)(upd);
            }
            api.exec_sql(db, "COMMIT;");
        }

        api.exec_sql(db, "BEGIN;");
        api.exec_sql(db, "DELETE FROM docs WHERE id > 10000;");
        api.exec_sql(db, "COMMIT;");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let pre_vac_disk = total_db_disk_bytes(db_path);

        let tq = Instant::now();
        let qj = api.prepare(
            db,
            "SELECT id FROM docs WHERE json_extract(meta, '$.city') = 'Istanbul' AND json_extract(meta, '$.tier') = 'vip';",
        );
        let mut jcnt = 0usize;
        while (api.step)(qj) == SQLITE_ROW {
            let id = (api.column_int64)(qj, 0);
            assert!(id <= 10_000);
            jcnt += 1;
        }
        assert_eq!(jcnt, 666);
        (api.finalize)(qj);

        let qf = api.prepare(
            db,
            "SELECT rowid, bm25(docs_fts) AS s FROM docs_fts WHERE docs_fts MATCH 'istanbul benchmark' ORDER BY s ASC, rowid ASC LIMIT 20;",
        );
        let mut fcnt = 0usize;
        while (api.step)(qf) == SQLITE_ROW {
            let id = (api.column_int64)(qf, 0);
            assert!(id <= 10_000);
            fcnt += 1;
        }
        assert_eq!(fcnt, 20);
        (api.finalize)(qf);
        let query_ms = tq.elapsed().as_secs_f64() * 1000.0;

        let tv = Instant::now();
        api.exec_sql(db, "VACUUM;");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let vac_ms = tv.elapsed().as_secs_f64() * 1000.0;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let post_vac_disk = total_db_disk_bytes(db_path);
        let (live, peak, _) = current_process_memory();
        api.verify_integrity_ok(db);
        (api.finalize)(ins);
        (api.finalize)(upd);
        (api.close)(db);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms,
            aux_ms: query_ms,
            ops: (CHURN_DOCS + 10_000) as u64,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: post_vac_disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!(
                "q={:.2}ms json=666 fts=20 vac={:.1}ms disk:{:.1}M->{:.1}M",
                query_ms,
                vac_ms,
                mib_u64(pre_vac_disk),
                mib_u64(post_vac_disk)
            ),
        }
    }
}

// ============================================================================
// #30 Steady-State Multi-AutoCheckpoint + Open-Loop Paced Mixed Workload (16 MiB Pool, WAL+FULL)
// ============================================================================

const SS_ROWS: i64 = 10_000;
const SS_OPS: usize = 2_000; // 70% reads / 30% durable 1 KiB updates -> triggers multiple 1 MiB auto-checkpoints!
const SS_ARRIVAL_US: u64 = 350; // Open-loop arrival schedule: ~2,857 req/s target rate (exposes checkpoint stalls!)

fn steady_state_openloop_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    // 1 MiB auto-checkpoint threshold, 16 MiB pool, WAL+FULL
    let db = Arc::new(Database::open(db_path, dt_opts(1024, true, 1024 * 1024, None)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql("CREATE TABLE ss (id BIGINT PRIMARY KEY, ver BIGINT NOT NULL, payload TEXT NOT NULL)")
        .unwrap();
    let ins = db.prepare("INSERT INTO ss VALUES ($1, $2, $3)").unwrap();
    for base in (1..=SS_ROWS).step_by(1000) {
        let end = (base + 999).min(SS_ROWS);
        conn.begin().unwrap();
        for id in base..=end {
            conn.execute_prepared(
                &ins,
                &[Value::Int64(id), Value::Int64(0), Value::Text(make_incompressible_pad(0x5500, id, 1000))],
            )
            .unwrap();
        }
        conn.commit().unwrap();
    }
    db.checkpoint().unwrap();

    let sel = db.prepare("SELECT ver, payload FROM ss WHERE id = $1").unwrap();
    let upd = db.prepare("UPDATE ss SET ver = $1, payload = $2 WHERE id = $3").unwrap();
    let mut rng = Rng64::new(0x0E4E_1009);
    let mut lats = Vec::with_capacity(SS_OPS);
    let mut max_stall_ms = 0.0f64;
    let mut writes_done = 0i64;
    let syncs_before = db.io_stats().1.sync_calls;

    let t0 = Instant::now();
    let mut early_ms = 0.0;
    let mut late_start = t0;
    for i in 0..SS_OPS {
        let scheduled = t0 + Duration::from_micros((i as u64) * SS_ARRIVAL_US);
        while Instant::now() < scheduled {
            std::hint::spin_loop();
        }
        if i == SS_OPS - 500 {
            late_start = Instant::now();
        }
        let k = rng.skewed_id(SS_ROWS);
        if rng.range_u64(100) < 70 {
            let r = conn.execute_prepared(&sel, &[Value::Int64(k)]).unwrap();
            assert_eq!(r.rows.len(), 1);
        } else {
            writes_done += 1;
            let payload = make_incompressible_pad(0x7700 ^ (writes_done as u64), k, 1000);
            conn.begin().unwrap();
            conn.execute_prepared(&upd, &[Value::Int64(writes_done), Value::Text(payload), Value::Int64(k)])
                .unwrap();
            conn.commit().unwrap();
        }
        // True open-loop latency measured from INTENDED arrival `scheduled` (no coordinated omission!)
        let lat_ms = Instant::now().saturating_duration_since(scheduled).as_secs_f64() * 1000.0;
        if lat_ms > max_stall_ms {
            max_stall_ms = lat_ms;
        }
        lats.push(lat_ms);
        if i == 499 {
            early_ms = t0.elapsed().as_secs_f64() * 1000.0;
        }
    }
    let late_ms = late_start.elapsed().as_secs_f64() * 1000.0;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let syncs_used = db.io_stats().1.sync_calls.saturating_sub(syncs_before);
    let (p50, p95, p99) = percentiles_ms(&mut lats);

    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(conn);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms: max_stall_ms,
        ops: SS_OPS as u64,
        p50_ms: p50,
        p95_ms: p95,
        p99_ms: p99,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "ol_p50={:.2}ms ol_p99={:.2}ms max={:.1}ms w={} syncs={} w1/w4={:.0}/{:.0}ms",
            p50, p99, max_stall_ms, writes_done, syncs_used, early_ms, late_ms
        ),
    }
}

fn steady_state_openloop_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        // 250 pages * 4 KiB = 1 MiB auto-checkpoint threshold, 16 MiB cache, WAL+FULL
        let db = api.open_wal(&db_path.to_string_lossy(), true, 16384, 250);
        api.exec_sql(
            db,
            "CREATE TABLE ss (id INTEGER PRIMARY KEY, ver INTEGER NOT NULL, payload TEXT NOT NULL);",
        );
        let ins = api.prepare(db, "INSERT INTO ss VALUES (?1, ?2, ?3);");
        for base in (1..=SS_ROWS).step_by(1000) {
            let end = (base + 999).min(SS_ROWS);
            api.exec_sql(db, "BEGIN IMMEDIATE;");
            for id in base..=end {
                let p = make_incompressible_pad(0x5500, id, 1000);
                (api.bind_int64)(ins, 1, id);
                (api.bind_int64)(ins, 2, 0);
                (api.bind_text)(ins, 3, p.as_ptr() as *const c_char, p.len() as c_int, SQLITE_TRANSIENT);
                assert_eq!((api.step)(ins), SQLITE_DONE);
                (api.reset)(ins);
            }
            api.exec_sql(db, "COMMIT;");
        }
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");

        let sel = api.prepare(db, "SELECT ver, payload FROM ss WHERE id = ?1;");
        let upd = api.prepare(db, "UPDATE ss SET ver = ?1, payload = ?2 WHERE id = ?3;");
        let mut rng = Rng64::new(0x0E4E_1009);
        let mut lats = Vec::with_capacity(SS_OPS);
        let mut max_stall_ms = 0.0f64;
        let mut writes_done = 0i64;

        let t0 = Instant::now();
        let mut early_ms = 0.0;
        let mut late_start = t0;
        for i in 0..SS_OPS {
            let scheduled = t0 + Duration::from_micros((i as u64) * SS_ARRIVAL_US);
            while Instant::now() < scheduled {
                std::hint::spin_loop();
            }
            if i == SS_OPS - 500 {
                late_start = Instant::now();
            }
            let k = rng.skewed_id(SS_ROWS);
            if rng.range_u64(100) < 70 {
                (api.bind_int64)(sel, 1, k);
                assert_eq!((api.step)(sel), SQLITE_ROW);
                let _v = (api.column_int64)(sel, 0);
                let _nb = (api.column_bytes)(sel, 1);
                (api.reset)(sel);
            } else {
                writes_done += 1;
                let payload = make_incompressible_pad(0x7700 ^ (writes_done as u64), k, 1000);
                api.exec_sql(db, "BEGIN IMMEDIATE;");
                (api.bind_int64)(upd, 1, writes_done);
                (api.bind_text)(upd, 2, payload.as_ptr() as *const c_char, payload.len() as c_int, SQLITE_TRANSIENT);
                (api.bind_int64)(upd, 3, k);
                assert_eq!((api.step)(upd), SQLITE_DONE);
                (api.reset)(upd);
                api.exec_sql(db, "COMMIT;");
            }
            let lat_ms = Instant::now().saturating_duration_since(scheduled).as_secs_f64() * 1000.0;
            if lat_ms > max_stall_ms {
                max_stall_ms = lat_ms;
            }
            lats.push(lat_ms);
            if i == 499 {
                early_ms = t0.elapsed().as_secs_f64() * 1000.0;
            }
        }
        let late_ms = late_start.elapsed().as_secs_f64() * 1000.0;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let (p50, p95, p99) = percentiles_ms(&mut lats);

        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        api.verify_integrity_ok(db);
        (api.finalize)(ins);
        (api.finalize)(sel);
        (api.finalize)(upd);
        (api.close)(db);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms,
            aux_ms: max_stall_ms,
            ops: SS_OPS as u64,
            p50_ms: p50,
            p95_ms: p95,
            p99_ms: p99,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!(
                "ol_p50={:.2}ms ol_p99={:.2}ms max={:.1}ms w={} w1/w4={:.0}/{:.0}ms",
                p50, p99, max_stall_ms, writes_done, early_ms, late_ms
            ),
        }
    }
}
