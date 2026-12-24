//! Regression tests for P0 fixes:
//! 1. Parameterized B+Tree PK range pushdown across `execute_prepared`, `execute_prepared_stream`,
//!    `execute_prepared_stream_refs`, and `open_prepared_cursor` (`SqlRowCursor`) + secondary index
//!    covering range scan after `UPDATE` (VersionStore GC watermark fix).
//! 2. Explicit error guard rejecting stateless `Database::execute_sql("BEGIN"|"COMMIT"|"ROLLBACK"|"SAVEPOINT")`.
//! 3. Clean-DB `checkpoint()` zero-fsync O(1) fast-path + non-blocking Phase-1 pre-flush under concurrency.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use dovetail_common::{DovetailError, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};

fn temp_db_path(tag: &str) -> std::path::PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "dovetail_p0_fix_{}_{}_{}",
        tag,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("test.dtdb")
}

fn cleanup_db(path: &std::path::Path) {
    if let Some(p) = path.parent() {
        let _ = std::fs::remove_dir_all(p);
    }
}

#[test]
fn parameterized_pk_range_pushdown_across_all_scan_and_stream_paths() {
    let path = temp_db_path("pk_range");
    let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
    let mut conn = Connection::new(db.clone());

    conn.execute_sql("CREATE TABLE items (id BIGINT PRIMARY KEY, score BIGINT NOT NULL, tag TEXT)")
        .unwrap();
    let ins = db.prepare("INSERT INTO items VALUES ($1, $2, $3)").unwrap();
    conn.begin().unwrap();
    for id in 1..=20_000i64 {
        conn.execute_prepared(
            &ins,
            &[
                Value::Int64(id),
                Value::Int64(id * 10),
                Value::Text(format!("t_{:05}", id)),
            ],
        )
        .unwrap();
    }
    conn.commit().unwrap();
    db.checkpoint().unwrap();

    let q_range = db
        .prepare("SELECT id, score FROM items WHERE id >= $1 AND id < $2")
        .unwrap();
    let q_between = db
        .prepare("SELECT id, score FROM items WHERE id BETWEEN $1 AND $2")
        .unwrap();
    let q_with_extra = db
        .prepare("SELECT id, score FROM items WHERE id >= $1 AND id < $2 AND score > $3")
        .unwrap();

    // 1. Direct execute_prepared (scan_table_rows_with_filter)
    let r1 = db
        .execute_prepared(&q_range, &[Value::Int64(15_000), Value::Int64(15_100)])
        .unwrap();
    assert_eq!(r1.rows.len(), 100);
    assert_eq!(r1.rows[0][0], Value::Int64(15_000));
    assert_eq!(r1.rows[99][0], Value::Int64(15_099));

    // Empty range (lo >= hi)
    let r_empty = db
        .execute_prepared(&q_range, &[Value::Int64(15_100), Value::Int64(15_000)])
        .unwrap();
    assert!(r_empty.rows.is_empty());

    // 2. Streaming SqlRowCursor (BTreeStreamState + BTreeScanCursor::with_range — used by PG Wire!)
    let (_, _, pool_before) = db.io_stats();
    let mut cur = conn
        .open_prepared_cursor(&q_range, &[Value::Int64(18_000), Value::Int64(18_050)])
        .unwrap();
    let mut cur_ids = Vec::new();
    while let Some(row) = cur.next_row().unwrap() {
        if let Value::Int64(id) = row[0] {
            cur_ids.push(id);
        }
    }
    let (_, _, pool_after) = db.io_stats();
    assert_eq!(cur_ids.len(), 50);
    assert_eq!(cur_ids[0], 18_000);
    assert_eq!(*cur_ids.last().unwrap(), 18_049);
    // Proves B+Tree range seek worked: scanning 50 rows out of 20,000 (~150 leaf pages) touches < 15 page ops!
    let page_ops = (pool_after.hits + pool_after.misses) - (pool_before.hits + pool_before.misses);
    assert!(
        page_ops < 25,
        "expected B+Tree range seek (<25 page ops), got {} (full table scan regression!)",
        page_ops
    );

    // 3. Zero-copy execute_prepared_stream_refs
    let (_, _, pool_before2) = db.io_stats();
    let mut ref_cnt = 0usize;
    let mut ref_first = -1i64;
    let mut ref_last = -1i64;
    db.execute_prepared_stream_refs(&q_between, &[Value::Int64(10_000), Value::Int64(10_099)], |vals| {
        if let Value::Int64(id) = vals[0].clone().to_owned() {
            if ref_cnt == 0 {
                ref_first = id;
            }
            ref_last = id;
            ref_cnt += 1;
        }
        true
    })
    .unwrap();
    let (_, _, pool_after2) = db.io_stats();
    assert_eq!(ref_cnt, 100);
    assert_eq!(ref_first, 10_000);
    assert_eq!(ref_last, 10_099);
    let page_ops2 =
        (pool_after2.hits + pool_after2.misses) - (pool_before2.hits + pool_before2.misses);
    assert!(
        page_ops2 < 25,
        "expected stream_refs B+Tree range seek (<25 page ops), got {}",
        page_ops2
    );

    // 4. PK range combined with non-PK residual filter
    let mut cur2 = conn
        .open_prepared_cursor(
            &q_with_extra,
            &[Value::Int64(5_000), Value::Int64(5_020), Value::Int64(50_100)],
        )
        .unwrap();
    let mut extra_ids = Vec::new();
    while let Some(row) = cur2.next_row().unwrap() {
        if let Value::Int64(id) = row[0] {
            extra_ids.push(id);
        }
    }
    assert_eq!(extra_ids, (5_011..5_020).collect::<Vec<i64>>());

    drop(conn);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn secondary_index_covering_range_scan_reclaims_version_store_immediately_after_update() {
    let path = temp_db_path("sec_idx_gc");
    let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
    let mut conn = Connection::new(db.clone());

    conn.execute_sql(
        "CREATE TABLE idx_t (id BIGINT PRIMARY KEY, score BIGINT NOT NULL); \
         CREATE INDEX idx_score ON idx_t(score);",
    )
    .unwrap();
    let ins = db.prepare("INSERT INTO idx_t VALUES ($1, $2)").unwrap();
    conn.begin().unwrap();
    for id in 1..=10_000i64 {
        conn.execute_prepared(&ins, &[Value::Int64(id), Value::Int64(id)])
            .unwrap();
    }
    conn.commit().unwrap();

    // Update 2,000 rows: after autocommit UPDATE finishes with zero active snapshots,
    // VersionStore MUST immediately reclaim all superseded versions so covering index scans stay active!
    conn.execute_sql("UPDATE idx_t SET score = score + 1 WHERE id <= 2000")
        .unwrap();

    let (_, _, pool_before) = db.io_stats();
    let rq = db
        .prepare("SELECT COUNT(*), SUM(score)::BIGINT FROM idx_t WHERE score >= $1 AND score <= $2")
        .unwrap();
    let res = conn
        .execute_prepared(&rq, &[Value::Int64(5001), Value::Int64(5100)])
        .unwrap();
    let (_, _, pool_after) = db.io_stats();

    assert_eq!(res.rows[0][0], Value::Int64(100));
    assert_eq!(res.rows[0][1], Value::Int64((5001..=5100i64).sum()));
    // Covering index-only scan touches only ~2-6 index B+Tree pages, NOT ~80+ main table pages!
    let page_ops = (pool_after.hits + pool_after.misses) - (pool_before.hits + pool_before.misses);
    assert!(
        page_ops < 15,
        "expected covering secondary index scan (<15 page ops), got {} (VersionStore GC watermark bug!)",
        page_ops
    );

    // Reversed operand order (`$1 <= score AND $2 >= score`) also returns exact rows
    let rq_rev = db
        .prepare("SELECT id, score FROM idx_t WHERE $1 <= score AND $2 >= score ORDER BY id")
        .unwrap();
    let rev = conn
        .execute_prepared(&rq_rev, &[Value::Int64(5001), Value::Int64(5005)])
        .unwrap();
    assert_eq!(rev.rows.len(), 5);

    drop(conn);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn stateless_database_rejects_explicit_txn_control_sql() {
    let path = temp_db_path("stateless_begin");
    let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());

    for sql in [
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "SAVEPOINT sp1",
        "ROLLBACK TO SAVEPOINT sp1",
        "RELEASE SAVEPOINT sp1",
    ] {
        let err = db.execute_sql(sql).expect_err(&format!(
            "Stateless Database::execute_sql({:?}) must return an error, not silently no-op",
            sql
        ));
        assert!(
            matches!(err, DovetailError::InvalidArgument(_)),
            "expected InvalidArgument for {:?}, got {:?}",
            sql,
            err
        );
    }

    // Stateful Connection continues to work seamlessly
    let mut conn = Connection::new(db.clone());
    conn.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)")
        .unwrap();
    conn.execute_sql("BEGIN").unwrap();
    conn.execute_sql("INSERT INTO t VALUES (1, 10)").unwrap();
    conn.execute_sql("ROLLBACK").unwrap();
    let cnt = conn.execute_sql("SELECT COUNT(*) FROM t").unwrap();
    assert_eq!(cnt.rows[0][0], Value::Int64(0));

    drop(conn);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn clean_checkpoint_is_zero_fsync_noop_and_preflush_checkpoint_preserves_concurrent_writes() {
    let path = temp_db_path("ckpt_fast_and_preflush");
    let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
    let mut conn = Connection::new(db.clone());

    conn.execute_sql("CREATE TABLE big (id BIGINT PRIMARY KEY, body TEXT NOT NULL)")
        .unwrap();
    let ins = db.prepare("INSERT INTO big VALUES ($1, $2)").unwrap();
    // Insert enough rows (~3.5 MiB) to dirty > 150 pages so Phase-1 pre-flush (>128 pages) triggers!
    let pad = "X".repeat(800);
    conn.begin().unwrap();
    for id in 1..=4_500i64 {
        conn.execute_prepared(&ins, &[Value::Int64(id), Value::Text(pad.clone())])
            .unwrap();
    }
    conn.commit().unwrap();

    // First checkpoint flushes > 150 pages (exercises Phase-1 non-blocking pre-flush + Phase-2 finalization)
    db.checkpoint().unwrap();

    // Second checkpoint on 100% clean DB MUST issue ZERO pager syncs and ZERO WAL syncs!
    let (pager_before, wal_before, _) = db.io_stats();
    db.checkpoint().unwrap();
    let (pager_after, wal_after, _) = db.io_stats();
    assert_eq!(
        pager_after.sync_calls, pager_before.sync_calls,
        "clean checkpoint must not fsync .dtdb/.dtdwb"
    );
    assert_eq!(
        wal_after.sync_calls, wal_before.sync_calls,
        "clean checkpoint must not fsync .dtwal"
    );

    // Concurrent writers committing while Phase-1 pre-flush checkpoint executes
    let stop = Arc::new(AtomicBool::new(false));
    let committed = Arc::new(AtomicUsize::new(0));
    let db_w = db.clone();
    let stop_w = stop.clone();
    let cmt_w = committed.clone();
    let writer = thread::spawn(move || {
        let mut c = Connection::new(db_w.clone());
        let p = db_w.prepare("INSERT INTO big VALUES ($1, $2)").unwrap();
        let mut next_id = 100_000i64;
        let p_str = "Y".repeat(600);
        while !stop_w.load(Ordering::Relaxed) && next_id < 100_300 {
            c.execute_prepared(&p, &[Value::Int64(next_id), Value::Text(p_str.clone())])
                .unwrap();
            next_id += 1;
            cmt_w.fetch_add(1, Ordering::AcqRel);
        }
    });

    // Dirty another ~200 pages and run checkpoint concurrently with the writer
    conn.begin().unwrap();
    for id in 5_001..=9_000i64 {
        conn.execute_prepared(&ins, &[Value::Int64(id), Value::Text(pad.clone())])
            .unwrap();
    }
    conn.commit().unwrap();
    db.checkpoint().unwrap();
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();

    let extra_written = committed.load(Ordering::Acquire) as i64;
    let expected_total = 4_500 + 4_000 + extra_written;
    assert_eq!(
        db.execute_sql("SELECT COUNT(*) FROM big").unwrap().rows[0][0],
        Value::Int64(expected_total)
    );
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(conn);
    drop(db);

    // Reopen fresh DB -> clean checkpoint on newly opened DB is ALSO zero-fsync!
    let db2 = Database::open(&path, DatabaseOptions::default()).unwrap();
    assert_eq!(db2.verify_integrity(false), vec!["ok".to_string()]);
    assert_eq!(
        db2.execute_sql("SELECT COUNT(*) FROM big").unwrap().rows[0][0],
        Value::Int64(expected_total)
    );
    db2.checkpoint().unwrap(); // flushes any trailing post-ckpt writer WAL
    let (pb2, wb2, _) = db2.io_stats();
    db2.checkpoint().unwrap();
    let (pa2, wa2, _) = db2.io_stats();
    assert_eq!(pa2.sync_calls, pb2.sync_calls);
    assert_eq!(wa2.sync_calls, wb2.sync_calls);
    drop(db2);
    cleanup_db(&path);
}

#[test]
fn p0_vacuum_crash_recovery_from_ready_marker() {
    let path = temp_db_path("vacuum_crash_recovery");
    {
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE v (id BIGINT PRIMARY KEY, payload TEXT);")
            .unwrap();
        conn.begin().unwrap();
        let ins = db.prepare("INSERT INTO v VALUES ($1, $2)").unwrap();
        let pad = "V".repeat(512);
        for id in 1..=2_000i64 {
            conn.execute_prepared(&ins, &[Value::Int64(id), Value::Text(pad.clone())])
                .unwrap();
        }
        conn.commit().unwrap();
        conn.execute_sql("DELETE FROM v WHERE id > 1000;").unwrap();
        // Produce a compacted image via vacuum_into to simulate `<db>.dtvacuum` + `.dtvacuum.ready`
        let stage_path = PathBuf::from(format!("{}.dtvacuum", path.display()));
        let ready_path = PathBuf::from(format!("{}.dtvacuum.ready", path.display()));
        db.vacuum_into(&stage_path).unwrap();
        let stage_len = std::fs::metadata(&stage_path).unwrap().len();
        let mut marker = [0u8; 20];
        marker[0..8].copy_from_slice(b"DTVACRDY");
        marker[8..16].copy_from_slice(&stage_len.to_le_bytes());
        let crc = dovetail_common::crc32c(&marker[0..16]);
        marker[16..20].copy_from_slice(&crc.to_le_bytes());
        std::fs::write(&ready_path, &marker).unwrap();
        drop(conn);
        drop(db);

        // Simulate a catastrophic mid-copy crash that half-overwrote/corrupted live `.dtdb`!
        {
            let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            use std::io::Write;
            f.write_all(&[0xDEu8; 4096]).unwrap();
            f.set_len(20_000).unwrap();
            f.sync_data().unwrap();
        }
    }

    // Reopen MUST atomically complete recovery from `.dtvacuum` and pass deep integrity_check!
    {
        let db2 = Database::open(&path, DatabaseOptions::default()).unwrap();
        assert_eq!(db2.verify_integrity(true), vec!["ok".to_string()]);
        assert_eq!(
            db2.execute_sql("SELECT COUNT(*), SUM(id)::BIGINT FROM v").unwrap().rows[0],
            vec![Value::Int64(1000), Value::Int64(500_500)]
        );
        assert!(!PathBuf::from(format!("{}.dtvacuum.ready", path.display())).exists());
        assert!(!PathBuf::from(format!("{}.dtvacuum", path.display())).exists());
    }
    cleanup_db(&path);
}

#[test]
fn p0_mvcc_snapshot_survives_delete_reinsert_and_batch_overwrite() {
    let path = temp_db_path("mvcc_del_reins");
    let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
    {
        let mut c = Connection::new(db.clone());
        c.execute_sql("CREATE TABLE lc (id BIGINT PRIMARY KEY, gen BIGINT, body TEXT);")
            .unwrap();
        c.execute_sql("CREATE INDEX idx_lc_gen ON lc (gen);").unwrap();
        for i in 1..=100i64 {
            c.execute_sql(&format!("INSERT INTO lc VALUES ({}, 1, 'init_{}');", i, i))
                .unwrap();
        }
    }

    // Open a snapshot before concurrent/subsequent DELETE + autocommit re-INSERT!
    let mut snap = Connection::new(db.clone());
    snap.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    assert_eq!(
        snap.execute_sql("SELECT COUNT(*), SUM(gen)::BIGINT FROM lc;")
            .unwrap()
            .rows[0],
        vec![Value::Int64(100), Value::Int64(100)]
    );

    // Autocommit DELETE followed by autocommit plain strict INSERT of the SAME PKs
    let mut writer = Connection::new(db.clone());
    for k in 1..=50i64 {
        writer
            .execute_sql(&format!("DELETE FROM lc WHERE id = {};", k))
            .unwrap();
        writer
            .execute_sql(&format!("INSERT INTO lc VALUES ({}, 99, 'reins_{}');", k, k))
            .unwrap();
    }
    // Also test multi-row batch INSERT overwriting deleted PKs 51..=70
    for k in 51..=70i64 {
        writer
            .execute_sql(&format!("DELETE FROM lc WHERE id = {};", k))
            .unwrap();
    }
    let mut batch_sql = String::from("INSERT INTO lc VALUES ");
    for k in 51..=70i64 {
        if k > 51 {
            batch_sql.push(',');
        }
        batch_sql.push_str(&format!("({}, 77, 'batch_{}')", k, k));
    }
    batch_sql.push(';');
    writer.execute_sql(&batch_sql).unwrap();

    // Force checkpoint & VersionStore GC while snapshot is STILL open!
    db.checkpoint().unwrap();

    // Snapshot MUST still observe the exact frozen 100 rows with SUM(gen) == 100!
    let snap_after = snap
        .execute_sql("SELECT COUNT(*), SUM(gen)::BIGINT FROM lc;")
        .unwrap()
        .rows[0]
        .clone();
    assert_eq!(
        snap_after,
        vec![Value::Int64(100), Value::Int64(100)],
        "Snapshot isolation violated after DELETE + re-INSERT + checkpoint!"
    );

    snap.commit().unwrap();
    drop(snap);
    drop(writer);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn p0_crash_after_dirty_eviction_preserves_page_count_and_integrity() {
    let path = temp_db_path("evict_crash_src");
    let copy_path = temp_db_path("evict_crash_copy");
    {
        // Tiny 64-page (1 MiB) buffer pool forces heavy dirty-page eviction BEFORE checkpoint()!
        let mut opts = DatabaseOptions::default();
        opts.buffer_pool_pages = 64;
        let db = Arc::new(Database::open(&path, opts).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE dur (id BIGINT PRIMARY KEY, v BIGINT, txt TEXT);")
            .unwrap();
        let ins = db.prepare("INSERT INTO dur VALUES ($1, $2, $3)").unwrap();
        let pad = "C".repeat(512);
        for batch in 0..10i64 {
            conn.begin().unwrap();
            for j in 1..=400i64 {
                let id = batch * 400 + j;
                conn.execute_prepared(
                    &ins,
                    &[
                        Value::Int64(id),
                        Value::Int64(id * 10),
                        Value::Text(pad.clone()),
                    ],
                )
                .unwrap();
            }
            conn.commit().unwrap();
        }
        // Snapshot live `.dtdb` + `.dtwal` BEFORE closing/checkpointing (simulates instant SIGKILL!)
        std::fs::copy(&path, &copy_path).unwrap();
        let src_wal = format!("{}.dtwal", path.display());
        let dst_wal = format!("{}.dtwal", copy_path.display());
        if PathBuf::from(&src_wal).exists() {
            std::fs::copy(&src_wal, &dst_wal).unwrap();
        }
        drop(conn);
        drop(db);
    }

    // Reopen crash snapshot: MUST recover all 4,000 rows AND pass deep verify_integrity(false)!
    {
        let db2 = Database::open(&copy_path, DatabaseOptions::default()).unwrap();
        let ic = db2.verify_integrity(false);
        assert_eq!(
            ic,
            vec!["ok".to_string()],
            "Deep integrity_check failed after dirty-eviction crash: {:?}",
            ic
        );
        assert_eq!(
            db2.execute_sql("SELECT COUNT(*) FROM dur;").unwrap().rows[0][0],
            Value::Int64(4_000)
        );
    }
    cleanup_db(&path);
    cleanup_db(&copy_path);
}
