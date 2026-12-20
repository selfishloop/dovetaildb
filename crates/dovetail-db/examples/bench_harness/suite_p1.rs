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
        let mut tampered = raw_db;
        // Flip 1 bit in page 2 payload (offset 32768 + 128)
        if tampered.len() > 32768 + 200 {
            tampered[32768 + 128] ^= 0x01;
        }
        std::fs::write(&tamper_copy, &tampered).unwrap();
        let tamper_rejected = match Database::open(&tamper_copy, dt_opts(512, false, 0, key)) {
            Err(_) => true,
            Ok(tdb) => {
                // If page 2 isn't loaded at open, reading table rows MUST hit Poly1305 tag error!
                let scan_err = tdb.execute_sql("SELECT COUNT(*) FROM vault").is_err();
                drop(tdb);
                scan_err
            }
        };
        cleanup_db(&tamper_copy);
        assert!(tamper_rejected, "CRITICAL: 1-bit page tamper was NOT rejected by Poly1305 AEAD!");
        "AEAD:leak=0 wrong_key=REJ tamper=REJ"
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
