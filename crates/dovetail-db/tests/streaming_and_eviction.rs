use std::sync::Arc;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_wal::SyncMode;

fn temp_db(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "dt_stream_evict_{}_{}.dtdb",
        name,
        std::process::id()
    ));
    for s in ["", ".dtwal", ".dtdwb", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", p.display(), s));
    }
    p
}

#[test]
fn streaming_cursor_mvcc_limit_offset_and_early_stop() {
    let path = temp_db("cursor_mvcc");
    let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, grp TEXT, val BIGINT)")
        .unwrap();
    let mut conn = Connection::new(db.clone());
    conn.begin().unwrap();
    let ins = db.prepare("INSERT INTO t VALUES ($1, $2, $3)").unwrap();
    for i in 1..=500i64 {
        let grp = if i % 2 == 0 { "even" } else { "odd" };
        conn.execute_prepared(&ins, &[Value::Int64(i), Value::Text(grp.into()), Value::Int64(i * 10)])
            .unwrap();
    }
    conn.commit().unwrap();

    // 1. Streaming cursor must activate on full scan & ORDER BY pk ASC
    let mut cur = conn
        .open_cursor("SELECT id, val FROM t ORDER BY id ASC", &[])
        .unwrap();
    assert!(cur.is_streaming(), "expected B+Tree streaming cursor");
    assert_eq!(cur.columns(), &["id", "val"]);

    // Read first 10 rows, then concurrently update row 500 in another transaction -> cursor must see old snapshot!
    let mut seen = Vec::new();
    for _ in 0..10 {
        let r = cur.next_row().unwrap().unwrap();
        seen.push((r[0].clone(), r[1].clone()));
    }
    db.execute_sql("UPDATE t SET val = 999999 WHERE id = 500")
        .unwrap();
    while let Some(r) = cur.next_row().unwrap() {
        seen.push((r[0].clone(), r[1].clone()));
    }
    assert_eq!(seen.len(), 500);
    assert_eq!(seen[0], (Value::Int64(1), Value::Int64(10)));
    assert_eq!(seen[499], (Value::Int64(500), Value::Int64(5000))); // snapshot isolated!

    // Fresh query sees updated row 500
    let fresh = db
        .execute_sql("SELECT val FROM t WHERE id = 500")
        .unwrap();
    assert_eq!(fresh.rows[0][0], Value::Int64(999999));

    // 2. LIMIT / OFFSET pushdown through execute_sql
    let lim = db
        .execute_sql("SELECT id, grp FROM t WHERE val >= 100 ORDER BY id ASC LIMIT 5 OFFSET 3")
        .unwrap();
    assert_eq!(lim.rows.len(), 5);
    assert_eq!(lim.rows[0][0], Value::Int64(13));
    assert_eq!(lim.rows[4][0], Value::Int64(17));

    // 3. LIMIT 0 returns 0 rows
    let zero = db.execute_sql("SELECT * FROM t LIMIT 0").unwrap();
    assert_eq!(zero.rows.len(), 0);
    assert_eq!(zero.columns, vec!["id", "grp", "val"]);

    // 4. execute_sql_stream early stop
    let mut count = 0usize;
    let (cols, _) = db
        .execute_sql_stream("SELECT id FROM t WHERE id >= 100", &[], |_row| {
            count += 1;
            count < 7
        })
        .unwrap();
    assert_eq!(cols, vec!["id"]);
    assert_eq!(count, 7);

    drop(conn);
    drop(db);
    for s in ["", ".dtwal", ".dtdwb", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", path.display(), s));
    }
}

#[test]
fn streaming_single_table_aggregates_and_empty_table_semantics() {
    let path = temp_db("agg_stream");
    let db = Database::open(&path, DatabaseOptions::default()).unwrap();
    db.execute_sql("CREATE TABLE m (id BIGINT PRIMARY KEY, k BIGINT, v BIGINT)")
        .unwrap();

    // Empty table: ungrouped aggregate returns 1 row [0, NULL, NULL, NULL, NULL]
    let empty_agg = db
        .execute_sql("SELECT COUNT(*), COUNT(v), SUM(v), MIN(v), MAX(v), AVG(v) FROM m")
        .unwrap();
    assert_eq!(empty_agg.rows.len(), 1);
    assert_eq!(
        empty_agg.rows[0],
        vec![
            Value::Int64(0),
            Value::Int64(0),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]
    );

    // Empty table: GROUP BY returns 0 rows
    let empty_gb = db
        .execute_sql("SELECT k, COUNT(*) FROM m GROUP BY k")
        .unwrap();
    assert_eq!(empty_gb.rows.len(), 0);

    // Populate with NULLs and values
    db.execute_sql(
        "INSERT INTO m VALUES (1, 10, 5), (2, 10, NULL), (3, 20, 15), (4, NULL, 100), (5, 20, 25)",
    )
    .unwrap();

    let agg = db
        .execute_sql("SELECT COUNT(*), COUNT(v), SUM(v), MIN(v), MAX(v) FROM m")
        .unwrap();
    assert_eq!(
        agg.rows[0],
        vec![
            Value::Int64(5),
            Value::Int64(4),
            Value::Int64(145),
            Value::Int64(5),
            Value::Int64(100),
        ]
    );

    let filt = db
        .execute_sql("SELECT COUNT(*), SUM(v) FROM m WHERE v >= 15")
        .unwrap();
    assert_eq!(filt.rows[0], vec![Value::Int64(3), Value::Int64(140)]);

    // GROUP BY + ORDER BY NULLS FIRST / LAST
    let gb_first = db
        .execute_sql("SELECT k, COUNT(*), SUM(v) FROM m GROUP BY k ORDER BY k ASC NULLS FIRST")
        .unwrap();
    assert_eq!(
        gb_first.rows,
        vec![
            vec![Value::Null, Value::Int64(1), Value::Int64(100)],
            vec![Value::Int64(10), Value::Int64(2), Value::Int64(5)],
            vec![Value::Int64(20), Value::Int64(2), Value::Int64(40)],
        ]
    );

    let gb_last = db
        .execute_sql("SELECT k, COUNT(*) FROM m GROUP BY k ORDER BY k DESC NULLS LAST")
        .unwrap();
    assert_eq!(
        gb_last.rows,
        vec![
            vec![Value::Int64(20), Value::Int64(2)],
            vec![Value::Int64(10), Value::Int64(2)],
            vec![Value::Null, Value::Int64(1)],
        ]
    );

    drop(db);
    for s in ["", ".dtwal", ".dtdwb", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", path.display(), s));
    }
}

#[test]
fn batch_dirty_eviction_tiny_pool_durability_and_reopen() {
    let path = temp_db("tiny_pool_evict");
    let total_rows = 8_000i64;
    let payload = "x".repeat(180); // ~240 bytes/row -> ~2 MiB (> 16-page 256 KiB pool!)

    {
        let opts = DatabaseOptions {
            buffer_pool_pages: 16, // 256 KiB pool -> forces many batch dirty evictions!
            sync_mode: SyncMode::Normal,
            wal_checkpoint_threshold_bytes: 0,
            ..DatabaseOptions::default()
        };
        let db = Database::open(&path, opts).unwrap();
        db.execute_sql("CREATE TABLE big (id BIGINT PRIMARY KEY, score BIGINT, body TEXT)")
            .unwrap();
        let tid = db.table_id("big").unwrap();
        let mut batch = Vec::with_capacity(500);
        for i in 1..=total_rows {
            batch.push((
                i,
                vec![
                    Value::Int64(i),
                    Value::Int64(i * 3),
                    Value::Text(format!("{}_{}", i, payload)),
                ],
            ));
            if batch.len() >= 500 {
                db.insert_batch_i64(tid, &batch).unwrap();
                batch.clear();
            }
        }
        if !batch.is_empty() {
            db.insert_batch_i64(tid, &batch).unwrap();
        }
        db.checkpoint().unwrap();
    }

    // Reopen fresh with tiny pool and verify EVERY row + integrity_check!
    {
        let opts = DatabaseOptions {
            buffer_pool_pages: 16,
            sync_mode: SyncMode::Normal,
            ..DatabaseOptions::default()
        };
        let db = Database::open(&path, opts).unwrap();
        let ic = db.execute_sql("PRAGMA integrity_check").unwrap();
        assert_eq!(ic.rows[0][0], Value::Text("ok".into()));

        let agg = db
            .execute_sql("SELECT COUNT(*), SUM(score) FROM big")
            .unwrap();
        let expected_sum: i64 = (1..=total_rows).map(|i| i * 3).sum();
        assert_eq!(agg.rows[0], vec![Value::Int64(total_rows), Value::Int64(expected_sum)]);

        let mut streamed = 0i64;
        db.execute_sql_stream("SELECT id, score FROM big ORDER BY id ASC", &[], |r| {
            streamed += 1;
            assert_eq!(r[0], Value::Int64(streamed));
            assert_eq!(r[1], Value::Int64(streamed * 3));
            true
        })
        .unwrap();
        assert_eq!(streamed, total_rows);
    }

    for s in ["", ".dtwal", ".dtdwb", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", path.display(), s));
    }
}
