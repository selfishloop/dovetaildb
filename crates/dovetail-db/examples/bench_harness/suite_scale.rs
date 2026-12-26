use std::ffi::{c_char, c_int};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use dovetail_common::{Value, ValueRef};
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_wal::SyncMode;

use crate::platform::{cleanup_db, current_process_memory, total_db_disk_bytes, WorkerResult};
use crate::sqlite_ffi::{SqliteApi, SQLITE_DONE, SQLITE_ROW, SQLITE_TRANSIENT};

const ROW_COUNT: i64 = 1_000_000;
const BATCH_SIZE: i64 = 4096;

#[inline]
fn row_user_id(i: i64) -> i64 {
    (i * 17) % 100_000
}
#[inline]
fn row_score(i: i64) -> i64 {
    (i * 73) % 10_000
}
#[inline]
fn row_status(i: i64) -> &'static str {
    if i % 2 == 0 {
        "ACTIVE"
    } else {
        "PAUSED"
    }
}
#[inline]
fn row_payload(i: i64) -> String {
    format!("user_event_payload_record_{:08}_region_eu_central", i)
}

fn expected_checksums() -> (i64, i64, u64) {
    let mut num_sum = 0i64;
    let mut score_sum = 0i64;
    let mut text_bytes = 0u64;
    for i in 1..=ROW_COUNT {
        let sc = row_score(i);
        score_sum += sc;
        num_sum = num_sum
            .wrapping_add(i)
            .wrapping_add(row_user_id(i))
            .wrapping_add(sc);
        text_bytes += 6 + 52;
    }
    (num_sum, score_sum, text_bytes)
}

fn dt_opts(pages: usize) -> DatabaseOptions {
    DatabaseOptions {
        buffer_pool_pages: pages,
        sync_mode: SyncMode::Normal,
        wal_checkpoint_threshold_bytes: 0,
        ..DatabaseOptions::default()
    }
}

/// Enough queries for a time well above the noise.
const LIMIT10_QUERIES: u64 = 20_000;

/// Runs a `scale` scenario. Note: `scale_1m_build` creates the persisted 1M-row DB in `db_path`;
/// all subsequent `scale_1m_*` read scenarios reopen that persisted DB in a fresh isolated process!
pub fn run(scenario: &str, engine: &str, db_path: &Path) -> WorkerResult {
    let (exp_num, exp_score, exp_tb) = expected_checksums();
    match (scenario, engine) {
        ("scale_1m_insert", "dovetail") => {
            cleanup_db(db_path);
            let t0 = Instant::now();
            let db = Arc::new(Database::open(db_path, dt_opts(4096)).unwrap());
            let mut conn = Connection::new(db.clone());
            conn.execute_sql(
                "CREATE TABLE items (id BIGINT PRIMARY KEY, user_id BIGINT NOT NULL, score BIGINT NOT NULL, status TEXT NOT NULL, payload TEXT NOT NULL)",
            )
            .unwrap();
            let stmt = db
                .prepare("INSERT INTO items VALUES ($1, $2, $3, $4, $5)")
                .unwrap();
            let mut i = 1i64;
            let mut params = vec![Value::Null; 5];
            while i <= ROW_COUNT {
                conn.begin().unwrap();
                let end = (i + BATCH_SIZE - 1).min(ROW_COUNT);
                for id in i..=end {
                    params[0] = Value::Int64(id);
                    params[1] = Value::Int64(row_user_id(id));
                    params[2] = Value::Int64(row_score(id));
                    params[3] = Value::Text(row_status(id).into());
                    params[4] = Value::Text(row_payload(id));
                    conn.execute_prepared(&stmt, &params).unwrap();
                }
                conn.commit().unwrap();
                i = end + 1;
            }
            db.checkpoint().unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let (pio, wio, _) = db.io_stats();
            let (live, peak, _) = current_process_memory();
            let disk = total_db_disk_bytes(db_path);
            let logical_bytes = (ROW_COUNT as f64) * 82.0; // 3x8B ints + 6B + 52B text
            let total_written =
                (pio.bytes_written + pio.dwb_bytes_written + wio.total_wal_bytes_written) as f64;
            let wa = total_written / logical_bytes;
            let sa = (disk as f64) / logical_bytes;
            drop(conn);
            drop(db);
            WorkerResult {
                elapsed_ms,
                aux_ms: 0.0,
                ops: ROW_COUNT as u64,
                p50_ms: 0.0,
                p95_ms: 0.0,
                p99_ms: 0.0,
                disk_bytes: disk,
                live_rss_bytes: live,
                peak_rss_bytes: peak,
                note: format!("WA={:.2}x SA={:.2}x syncs={}", wa, sa, pio.sync_calls + wio.sync_calls),
            }
        }

        ("scale_1m_insert", "sqlite") => {
            cleanup_db(db_path);
            let api = SqliteApi::load_default().expect("sqlite3 library not found");
            let t0 = Instant::now();
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
                api.exec_sql(
                    db,
                    "CREATE TABLE items (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, score INTEGER NOT NULL, status TEXT NOT NULL, payload TEXT NOT NULL);",
                );
                let stmt = api.prepare(db, "INSERT INTO items VALUES (?1, ?2, ?3, ?4, ?5);");
                let mut i = 1i64;
                while i <= ROW_COUNT {
                    api.exec_sql(db, "BEGIN;");
                    let end = (i + BATCH_SIZE - 1).min(ROW_COUNT);
                    for id in i..=end {
                        let st = row_status(id);
                        let pl = row_payload(id);
                        (api.bind_int64)(stmt, 1, id);
                        (api.bind_int64)(stmt, 2, row_user_id(id));
                        (api.bind_int64)(stmt, 3, row_score(id));
                        (api.bind_text)(stmt, 4, st.as_ptr() as *const c_char, st.len() as c_int, SQLITE_TRANSIENT);
                        (api.bind_text)(stmt, 5, pl.as_ptr() as *const c_char, pl.len() as c_int, SQLITE_TRANSIENT);
                        assert_eq!((api.step)(stmt), SQLITE_DONE);
                        (api.reset)(stmt);
                    }
                    api.exec_sql(db, "COMMIT;");
                    i = end + 1;
                }
                (api.finalize)(stmt);
                api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let (live, peak, _) = current_process_memory();
                let disk = total_db_disk_bytes(db_path);
                (api.close)(db);
                WorkerResult {
                    elapsed_ms,
                    aux_ms: 0.0,
                    ops: ROW_COUNT as u64,
                    p50_ms: 0.0,
                    p95_ms: 0.0,
                    p99_ms: 0.0,
                    disk_bytes: disk,
                    live_rss_bytes: live,
                    peak_rss_bytes: peak,
                    note: "WAL+NORMAL 64MiB".into(),
                }
            }
        }

        ("scale_1m_select_64m" | "scale_1m_select_16m", "dovetail") => {
            let pages = if scenario.ends_with("16m") { 1024 } else { 4096 };
            let db = Database::open(db_path, dt_opts(pages)).unwrap();
            let stmt = db
                .prepare("SELECT id, user_id, score, status, payload FROM items")
                .unwrap();
            let t0 = Instant::now();
            let mut rows = 0u64;
            let mut nsum = 0i64;
            let mut tb = 0u64;
            db.execute_prepared_stream_refs(&stmt, &[], |r| {
                rows += 1;
                if let ValueRef::Int64(v) = r[0] { nsum = nsum.wrapping_add(v); }
                if let ValueRef::Int64(v) = r[1] { nsum = nsum.wrapping_add(v); }
                if let ValueRef::Int64(v) = r[2] { nsum = nsum.wrapping_add(v); }
                if let ValueRef::Text(s) = r[3] { tb += s.len() as u64; }
                if let ValueRef::Text(s) = r[4] { tb += s.len() as u64; }
                true
            })
            .unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(rows, ROW_COUNT as u64);
            assert_eq!(nsum, exp_num);
            assert_eq!(tb, exp_tb);
            let (pio, _, bp) = db.io_stats();
            let logical_bytes = (ROW_COUNT as f64) * 82.0;
            let ra = (pio.bytes_read as f64) / logical_bytes;
            let hit_pct = if bp.hits + bp.misses > 0 {
                (bp.hits as f64) * 100.0 / ((bp.hits + bp.misses) as f64)
            } else {
                0.0
            };
            let (live, peak, _) = current_process_memory();
            let disk = total_db_disk_bytes(db_path);
            drop(db);
            WorkerResult {
                elapsed_ms,
                aux_ms: 0.0,
                ops: rows,
                p50_ms: 0.0,
                p95_ms: 0.0,
                p99_ms: 0.0,
                disk_bytes: disk,
                live_rss_bytes: live,
                peak_rss_bytes: peak,
                note: format!("RA={:.2}x hit={:.1}% OS:warm-unflushed", ra, hit_pct),
            }
        }

        ("scale_1m_select_64m" | "scale_1m_select_16m", "sqlite") => {
            let cache_kib = if scenario.ends_with("16m") { 16384 } else { 65536 };
            let api = SqliteApi::load_default().expect("sqlite3 library not found");
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), false, cache_kib, 0);
                let stmt = api.prepare(db, "SELECT id, user_id, score, status, payload FROM items;");
                let t0 = Instant::now();
                let mut rows = 0u64;
                let mut nsum = 0i64;
                let mut tb = 0u64;
                while (api.step)(stmt) == SQLITE_ROW {
                    rows += 1;
                    nsum = nsum
                        .wrapping_add((api.column_int64)(stmt, 0))
                        .wrapping_add((api.column_int64)(stmt, 1))
                        .wrapping_add((api.column_int64)(stmt, 2));
                    if !(api.column_text)(stmt, 3).is_null() {
                        tb += (api.column_bytes)(stmt, 3) as u64;
                    }
                    if !(api.column_text)(stmt, 4).is_null() {
                        tb += (api.column_bytes)(stmt, 4) as u64;
                    }
                }
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(rows, ROW_COUNT as u64);
                assert_eq!(nsum, exp_num);
                assert_eq!(tb, exp_tb);
                let (live, peak, _) = current_process_memory();
                let disk = total_db_disk_bytes(db_path);
                (api.finalize)(stmt);
                (api.close)(db);
                WorkerResult {
                    elapsed_ms,
                    aux_ms: 0.0,
                    ops: rows,
                    p50_ms: 0.0,
                    p95_ms: 0.0,
                    p99_ms: 0.0,
                    disk_bytes: disk,
                    live_rss_bytes: live,
                    peak_rss_bytes: peak,
                    note: "5-col step OS:warm-unflushed".into(),
                }
            }
        }

        ("scale_1m_agg_groupby", "dovetail") => {
            let db = Database::open(db_path, dt_opts(4096)).unwrap();
            let t0 = Instant::now();
            let r1 = db
                .execute_sql("SELECT COUNT(*), SUM(score) FROM items WHERE score >= 0")
                .unwrap();
            let agg_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(r1.rows[0].iter().map(crate::platform::whole).collect::<Vec<_>>(), [ROW_COUNT, exp_score]);

            let t1 = Instant::now();
            let r2 = db
                .execute_sql("SELECT status, COUNT(*), SUM(score) FROM items GROUP BY status ORDER BY status")
                .unwrap();
            let gb_ms = t1.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(r2.rows.len(), 2);
            let (live, peak, _) = current_process_memory();
            let disk = total_db_disk_bytes(db_path);
            drop(db);
            WorkerResult {
                elapsed_ms: agg_ms + gb_ms,
                aux_ms: gb_ms,
                ops: (ROW_COUNT * 2) as u64,
                p50_ms: 0.0,
                p95_ms: 0.0,
                p99_ms: 0.0,
                disk_bytes: disk,
                live_rss_bytes: live,
                peak_rss_bytes: peak,
                note: format!("agg={:.1}ms gb={:.1}ms", agg_ms, gb_ms),
            }
        }

        ("scale_1m_agg_groupby", "sqlite") => {
            let api = SqliteApi::load_default().expect("sqlite3 library not found");
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
                let s1 = api.prepare(db, "SELECT COUNT(*), SUM(score) FROM items WHERE score >= 0;");
                let t0 = Instant::now();
                assert_eq!((api.step)(s1), SQLITE_ROW);
                assert_eq!((api.column_int64)(s1, 0), ROW_COUNT);
                assert_eq!((api.column_int64)(s1, 1), exp_score);
                let agg_ms = t0.elapsed().as_secs_f64() * 1000.0;
                (api.finalize)(s1);

                let s2 = api.prepare(
                    db,
                    "SELECT status, COUNT(*), SUM(score) FROM items GROUP BY status ORDER BY status;",
                );
                let t1 = Instant::now();
                let mut g = 0;
                while (api.step)(s2) == SQLITE_ROW {
                    let _ = (api.column_int64)(s2, 1);
                    let _ = (api.column_int64)(s2, 2);
                    g += 1;
                }
                let gb_ms = t1.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(g, 2);
                (api.finalize)(s2);
                let (live, peak, _) = current_process_memory();
                let disk = total_db_disk_bytes(db_path);
                (api.close)(db);
                WorkerResult {
                    elapsed_ms: agg_ms + gb_ms,
                    aux_ms: gb_ms,
                    ops: (ROW_COUNT * 2) as u64,
                    p50_ms: 0.0,
                    p95_ms: 0.0,
                    p99_ms: 0.0,
                    disk_bytes: disk,
                    live_rss_bytes: live,
                    peak_rss_bytes: peak,
                    note: format!("agg={:.1}ms gb={:.1}ms", agg_ms, gb_ms),
                }
            }
        }

        ("scale_1m_topk_orderby", "dovetail") => {
            let db = Database::open(db_path, dt_opts(4096)).unwrap();
            let t0 = Instant::now();
            let res = db
                .execute_sql("SELECT id, score, status FROM items ORDER BY score DESC, id ASC LIMIT 20")
                .unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(res.rows.len(), 20);
            assert_eq!(res.rows[0][1], Value::Int64(9999));
            let (live, peak, _) = current_process_memory();
            let disk = total_db_disk_bytes(db_path);
            drop(db);
            WorkerResult {
                elapsed_ms,
                aux_ms: 0.0,
                ops: ROW_COUNT as u64,
                p50_ms: 0.0,
                p95_ms: 0.0,
                p99_ms: 0.0,
                disk_bytes: disk,
                live_rss_bytes: live,
                peak_rss_bytes: peak,
                note: "ORDER BY score DESC LIMIT 20".into(),
            }
        }

        ("scale_1m_topk_orderby", "sqlite") => {
            let api = SqliteApi::load_default().expect("sqlite3 library not found");
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
                let stmt = api.prepare(
                    db,
                    "SELECT id, score, status FROM items ORDER BY score DESC, id ASC LIMIT 20;",
                );
                let t0 = Instant::now();
                let mut rows = 0;
                let mut first_score = -1;
                while (api.step)(stmt) == SQLITE_ROW {
                    let sc = (api.column_int64)(stmt, 1);
                    if rows == 0 {
                        first_score = sc;
                    }
                    let _ = (api.column_text)(stmt, 2);
                    rows += 1;
                }
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(rows, 20);
                assert_eq!(first_score, 9999);
                let (live, peak, _) = current_process_memory();
                let disk = total_db_disk_bytes(db_path);
                (api.finalize)(stmt);
                (api.close)(db);
                WorkerResult {
                    elapsed_ms,
                    aux_ms: 0.0,
                    ops: ROW_COUNT as u64,
                    p50_ms: 0.0,
                    p95_ms: 0.0,
                    p99_ms: 0.0,
                    disk_bytes: disk,
                    live_rss_bytes: live,
                    peak_rss_bytes: peak,
                    note: "ORDER BY score DESC LIMIT 20".into(),
                }
            }
        }

        ("scale_1m_limit10", "dovetail") => {
            let db = Database::open(db_path, dt_opts(4096)).unwrap();
            let stmt = db
                .prepare("SELECT id, user_id, score, status, payload FROM items LIMIT 10")
                .unwrap();
            let iters = LIMIT10_QUERIES;
            let t0 = Instant::now();
            let mut total_rows = 0usize;
            for _ in 0..iters {
                let res = db.execute_prepared(&stmt, &[]).unwrap();
                total_rows += res.rows.len();
            }
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(total_rows, (iters * 10) as usize);
            let (live, peak, _) = current_process_memory();
            let disk = total_db_disk_bytes(db_path);
            drop(db);
            WorkerResult {
                elapsed_ms,
                aux_ms: 0.0,
                ops: iters * 10,
                p50_ms: 0.0,
                p95_ms: 0.0,
                p99_ms: 0.0,
                disk_bytes: disk,
                live_rss_bytes: live,
                peak_rss_bytes: peak,
                note: format!("{LIMIT10_QUERIES}x prepared LIMIT 10 (all 5 cols)"),
            }
        }

        ("scale_1m_limit10", "sqlite") => {
            let api = SqliteApi::load_default().expect("sqlite3 library not found");
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
                let stmt = api.prepare(
                    db,
                    "SELECT id, user_id, score, status, payload FROM items LIMIT 10;",
                );
                let iters = LIMIT10_QUERIES;
                let t0 = Instant::now();
                let mut total_rows = 0usize;
                for _ in 0..iters {
                    while (api.step)(stmt) == SQLITE_ROW {
                        let _ = (api.column_int64)(stmt, 0);
                        let _ = (api.column_int64)(stmt, 1);
                        let _ = (api.column_int64)(stmt, 2);
                        let _ = (api.column_int64)(stmt, 3);
                        let _ = (api.column_text)(stmt, 4);
                        total_rows += 1;
                    }
                    (api.reset)(stmt);
                }
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(total_rows, (iters * 10) as usize);
                let (live, peak, _) = current_process_memory();
                let disk = total_db_disk_bytes(db_path);
                (api.finalize)(stmt);
                (api.close)(db);
                WorkerResult {
                    elapsed_ms,
                    aux_ms: 0.0,
                    ops: iters * 10,
                    p50_ms: 0.0,
                    p95_ms: 0.0,
                    p99_ms: 0.0,
                    disk_bytes: disk,
                    live_rss_bytes: live,
                    peak_rss_bytes: peak,
                    note: format!("{LIMIT10_QUERIES}x prepared LIMIT 10 (all 5 cols)"),
                }
            }
        }

        _ => panic!("unknown scale scenario/engine: {}/{}", scenario, engine),
    }
}
