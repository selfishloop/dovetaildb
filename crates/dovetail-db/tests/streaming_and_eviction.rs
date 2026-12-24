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
    cleanup(&p);
    p
}

fn cleanup(path: &std::path::Path) {
    for s in ["", ".dtwal", ".dtdwb", ".lock", ".dtspill"] {
        let _ = std::fs::remove_file(format!("{}{}", path.display(), s));
    }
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
    for i in 1..=5000i64 {
        let grp = if i % 2 == 0 { "even" } else { "odd" };
        conn.execute_prepared(&ins, &[Value::Int64(i), Value::Text(grp.into()), Value::Int64(i * 10)])
            .unwrap();
    }
    conn.commit().unwrap();

    let mut cur = conn
        .open_cursor("SELECT id, val FROM t ORDER BY id ASC", &[])
        .unwrap();
    assert!(cur.is_streaming(), "expected B+Tree streaming cursor");
    assert_eq!(cur.columns(), &["id", "val"]);

    let mut seen = Vec::new();
    for _ in 0..10 {
        let r = cur.next_row().unwrap().unwrap();
        seen.push((r[0].clone(), r[1].clone()));
    }
    db.execute_sql("UPDATE t SET val = 999999 WHERE id = 5000")
        .unwrap();
    while let Some(r) = cur.next_row().unwrap() {
        seen.push((r[0].clone(), r[1].clone()));
    }
    assert_eq!(seen.len(), 5000);
    assert_eq!(seen[0], (Value::Int64(1), Value::Int64(10)));
    assert_eq!(seen[4999], (Value::Int64(5000), Value::Int64(50000)));

    let fresh = db
        .execute_sql("SELECT val FROM t WHERE id = 5000")
        .unwrap();
    assert_eq!(fresh.rows[0][0], Value::Int64(999999));

    let lim = db
        .execute_sql("SELECT id, grp FROM t WHERE val >= 100 ORDER BY id ASC LIMIT 5 OFFSET 3")
        .unwrap();
    assert_eq!(lim.rows.len(), 5);
    assert_eq!(lim.rows[0][0], Value::Int64(13));
    assert_eq!(lim.rows[4][0], Value::Int64(17));

    let zero = db.execute_sql("SELECT * FROM t LIMIT 0").unwrap();
    assert_eq!(zero.rows.len(), 0);
    assert_eq!(zero.columns, vec!["id", "grp", "val"]);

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
    cleanup(&path);
}

#[test]
fn streaming_single_table_aggregates_and_empty_table_semantics() {
    let path = temp_db("agg_stream");
    let db = Database::open(&path, DatabaseOptions::default()).unwrap();
    db.execute_sql("CREATE TABLE m (id BIGINT PRIMARY KEY, k BIGINT, v BIGINT)")
        .unwrap();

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

    let empty_gb = db
        .execute_sql("SELECT k, COUNT(*) FROM m GROUP BY k")
        .unwrap();
    assert_eq!(empty_gb.rows.len(), 0);

    db.execute_sql(
        "INSERT INTO m VALUES (1, 10, 5), (2, 10, NULL), (3, 20, 15), (4, NULL, 100), (5, 20, 25)",
    )
    .unwrap();

    let agg = db
        .execute_sql("SELECT COUNT(*), COUNT(v), SUM(v)::BIGINT, MIN(v), MAX(v) FROM m")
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
        .execute_sql("SELECT COUNT(*), SUM(v)::BIGINT FROM m WHERE v >= 15")
        .unwrap();
    assert_eq!(filt.rows[0], vec![Value::Int64(3), Value::Int64(140)]);

    let gb_first = db
        .execute_sql("SELECT k, COUNT(*), SUM(v)::BIGINT FROM m GROUP BY k ORDER BY k ASC NULLS FIRST")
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
    cleanup(&path);
}

#[test]
fn batch_dirty_eviction_tiny_pool_durability_and_reopen() {
    let path = temp_db("tiny_pool_evict");
    let total_rows = 8_000i64;
    let payload = "x".repeat(180);

    {
        let opts = DatabaseOptions {
            buffer_pool_pages: 16,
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
            .execute_sql("SELECT COUNT(*), SUM(score)::BIGINT FROM big")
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

    cleanup(&path);
}

#[test]
fn streaming_topk_order_by_limit_offset_and_nulls() {
    let path = temp_db("topk_stream");
    let db = Database::open(&path, DatabaseOptions::default()).unwrap();
    db.execute_sql("CREATE TABLE scores (id BIGINT PRIMARY KEY, score BIGINT, label TEXT)")
        .unwrap();
    let tid = db.table_id("scores").unwrap();
    let mut batch = Vec::new();
    for i in 1..=2_000i64 {
        let sc = if i % 100 == 0 {
            Value::Null
        } else {
            Value::Int64((i * 73) % 500)
        };
        batch.push((i, vec![Value::Int64(i), sc, Value::Text(format!("row_{}", i))]));
    }
    db.insert_batch_i64(tid, &batch).unwrap();

    let top = db
        .execute_sql(
            "SELECT id, score, label FROM scores ORDER BY score DESC NULLS LAST, id ASC LIMIT 10 OFFSET 2",
        )
        .unwrap();
    assert_eq!(top.rows.len(), 10);
    for w in top.rows.windows(2) {
        let (Value::Int64(id1), Value::Int64(s1)) = (&w[0][0], &w[0][1]) else {
            panic!("expected non-null top rows");
        };
        let (Value::Int64(id2), Value::Int64(s2)) = (&w[1][0], &w[1][1]) else {
            panic!("expected non-null top rows");
        };
        assert!(s1 > s2 || (s1 == s2 && id1 < id2));
    }

    let nf = db
        .execute_sql("SELECT id, score FROM scores ORDER BY score DESC NULLS FIRST, id ASC LIMIT 5")
        .unwrap();
    assert_eq!(nf.rows.len(), 5);
    for (idx, r) in nf.rows.iter().enumerate() {
        assert_eq!(r[1], Value::Null);
        assert_eq!(r[0], Value::Int64(((idx + 1) * 100) as i64));
    }

    drop(db);
    cleanup(&path);
}

#[test]
fn uncommitted_spill_large_txn_tiny_pool_and_rollback() {
    let path = temp_db("nosteal_spill");
    let total = 3_000i64;
    let pad = "s".repeat(200);

    {
        let opts = DatabaseOptions {
            buffer_pool_pages: 16,
            sync_mode: SyncMode::Normal,
            wal_checkpoint_threshold_bytes: 0,
            ..DatabaseOptions::default()
        };
        let db = Arc::new(Database::open(&path, opts).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE spill_t (id BIGINT PRIMARY KEY, body TEXT)")
            .unwrap();
        let ins = db.prepare("INSERT INTO spill_t VALUES ($1, $2)").unwrap();

        conn.begin().unwrap();
        for i in 1..=1_500i64 {
            let k = ((i * 7919) % 100_000) + 1;
            conn.execute_prepared(&ins, &[Value::Int64(k), Value::Text(format!("{}_{}", k, pad))])
                .unwrap();
        }
        conn.rollback().unwrap();
        assert_eq!(
            conn.execute_sql("SELECT COUNT(*) FROM spill_t").unwrap().rows[0][0],
            Value::Int64(0)
        );

        conn.begin().unwrap();
        for i in 1..=total {
            let k = 1 + ((i - 1) * 1009) % total;
            conn.execute_prepared(&ins, &[Value::Int64(k), Value::Text(format!("ok_{}_{}", k, pad))])
                .unwrap();
        }
        conn.commit().unwrap();
        db.checkpoint().unwrap();
    }

    {
        let db = Database::open(&path, DatabaseOptions::default()).unwrap();
        assert_eq!(
            db.execute_sql("PRAGMA integrity_check").unwrap().rows[0][0],
            Value::Text("ok".into())
        );
        assert_eq!(
            db.execute_sql("SELECT COUNT(*) FROM spill_t").unwrap().rows[0][0],
            Value::Int64(total)
        );
    }

    cleanup(&path);
}

#[test]
fn vacuum_physically_shrinks_file_and_preserves_data() {
    let path = temp_db("vacuum_shrink");
    let pad = "v".repeat(200);
    {
        let opts = DatabaseOptions {
            buffer_pool_pages: 512,
            sync_mode: SyncMode::Normal,
            wal_checkpoint_threshold_bytes: 0,
            ..DatabaseOptions::default()
        };
        let db = Database::open(&path, opts).unwrap();
        db.execute_sql("CREATE TABLE vt (id BIGINT PRIMARY KEY, tag BIGINT, body TEXT)")
            .unwrap();
        db.execute_sql("CREATE INDEX idx_vtag ON vt(tag)").unwrap();
        let tid = db.table_id("vt").unwrap();
        let batch: Vec<(i64, Vec<Value>)> = (1..=15_000i64)
            .map(|i| (i, vec![Value::Int64(i), Value::Int64(i % 100), Value::Text(format!("{}_{}", i, pad))]))
            .collect();
        db.insert_batch_i64(tid, &batch).unwrap();
        db.execute_sql("DELETE FROM vt WHERE id > 3000").unwrap();
        db.checkpoint().unwrap();

        let pre_len = std::fs::metadata(&path).unwrap().len();
        db.execute_sql("VACUUM").unwrap();
        let post_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            post_len < pre_len / 2,
            "expected VACUUM to shrink .dtdb by >50%, pre={} post={}",
            pre_len,
            post_len
        );
    }

    {
        let db = Database::open(&path, DatabaseOptions::default()).unwrap();
        assert_eq!(
            db.execute_sql("PRAGMA integrity_check").unwrap().rows[0][0],
            Value::Text("ok".into())
        );
        assert_eq!(
            db.execute_sql("SELECT COUNT(*) FROM vt").unwrap().rows[0][0],
            Value::Int64(3_000)
        );
        assert_eq!(
            db.execute_sql("SELECT COUNT(*) FROM vt WHERE tag = 42").unwrap().rows[0][0],
            Value::Int64(30)
        );
    }

    cleanup(&path);
}

#[test]
fn key8_leaf_prefix_downgrade_null_transitions_and_large_varlen_rows() {
    let path = temp_db("key8_compact_v2");
    {
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql("CREATE TABLE kv2 (id BIGINT PRIMARY KEY, val BIGINT, note TEXT)")
            .unwrap();
        let ins = db.prepare("INSERT INTO kv2 VALUES ($1, $2, $3)").unwrap();
        let upd = db.prepare("UPDATE kv2 SET val = $1 WHERE id = $2").unwrap();

        // Mix positive, negative, zero, and 64-bit boundary keys to exercise LEAF_FLAG_KEY8_PREFIX
        // promotion, downgrade to general-key leaf, and split across distinct high-32-bit prefixes!
        let special_keys: Vec<i64> = vec![
            i64::MIN,
            -10_000_000_000,
            -100,
            -1,
            0,
            1,
            42,
            (1i64 << 31) - 1,
            1i64 << 31,
            10_000_000_000,
            i64::MAX,
        ];
        conn.begin().unwrap();
        for &k in &special_keys {
            conn.execute_prepared(&ins, &[Value::Int64(k), Value::Int64(k & 0xFFFF), Value::Text(format!("k_{}", k))])
                .unwrap();
        }
        // Also insert a >70 KiB varlen row to exercise ROW_FLAG_LARGE_VARLEN (u32 offsets)!
        let huge = "X".repeat(72_000);
        conn.execute_prepared(&ins, &[Value::Int64(999), Value::Int64(777), Value::Text(huge.clone())])
            .unwrap();
        conn.commit().unwrap();

        // Exercise FastPkUpdatePlan: non-null -> NULL (grows header) -> non-null -> in-place update!
        conn.begin().unwrap();
        conn.execute_prepared(&upd, &[Value::Null, Value::Int64(42)])
            .unwrap();
        conn.commit().unwrap();
        assert_eq!(
            conn.execute_sql("SELECT val FROM kv2 WHERE id = 42").unwrap().rows[0][0],
            Value::Null
        );

        conn.begin().unwrap();
        conn.execute_prepared(&upd, &[Value::Int64(12345), Value::Int64(42)])
            .unwrap();
        conn.commit().unwrap();
        assert_eq!(
            conn.execute_sql("SELECT val FROM kv2 WHERE id = 42").unwrap().rows[0][0],
            Value::Int64(12345)
        );

        let r_huge = conn.execute_sql("SELECT note FROM kv2 WHERE id = 999").unwrap();
        assert_eq!(r_huge.rows[0][0], Value::Text(huge));
        db.checkpoint().unwrap();
    }

    {
        let db = Database::open(&path, DatabaseOptions::default()).unwrap();
        assert_eq!(
            db.execute_sql("PRAGMA integrity_check").unwrap().rows[0][0],
            Value::Text("ok".into())
        );
        let ordered = db.execute_sql("SELECT id FROM kv2 ORDER BY id ASC").unwrap();
        assert_eq!(ordered.rows.len(), 12);
        assert_eq!(ordered.rows[0][0], Value::Int64(i64::MIN));
        assert_eq!(ordered.rows[11][0], Value::Int64(i64::MAX));
    }

    cleanup(&path);
}

#[test]
fn batch_ops_wal_single_pass_and_encrypted_crash_recovery() {
    for encrypted in [false, true] {
        let path = temp_db(if encrypted { "wal_batch_enc" } else { "wal_batch_plain" });
        let snap = path.with_extension("crash_copy");
        cleanup(&snap);
        let key = if encrypted { Some([0x5Au8; 32]) } else { None };
        let opts = || DatabaseOptions {
            buffer_pool_pages: 256,
            sync_mode: SyncMode::Full,
            wal_checkpoint_threshold_bytes: 0,
            encryption_key: key,
            ..DatabaseOptions::default()
        };

        {
            let db = Arc::new(Database::open(&path, opts()).unwrap());
            let mut conn = Connection::new(db.clone());
            conn.execute_sql("CREATE TABLE brec (id BIGINT PRIMARY KEY, body TEXT)")
                .unwrap();
            db.checkpoint().unwrap();

            let ins = db.prepare("INSERT INTO brec VALUES ($1, $2)").unwrap();
            conn.begin().unwrap();
            for i in 1..=5_000i64 {
                conn.execute_prepared(&ins, &[Value::Int64(i), Value::Text(format!("batch_row_{}", i))])
                    .unwrap();
            }
            conn.commit().unwrap();

            // Delete a batch in another txn
            conn.execute_sql("DELETE FROM brec WHERE id > 4000").unwrap();

            // Snapshot uncheckpointed `.dtdb` + `.dtwal` (simulating abrupt power loss)
            std::fs::copy(&path, &snap).unwrap();
            std::fs::copy(
                format!("{}.dtwal", path.display()),
                format!("{}.dtwal", snap.display()),
            )
            .unwrap();
        }

        {
            let db2 = Database::open(&snap, opts()).unwrap();
            assert_eq!(
                db2.execute_sql("PRAGMA integrity_check").unwrap().rows[0][0],
                Value::Text("ok".into())
            );
            assert_eq!(
                db2.execute_sql("SELECT COUNT(*) FROM brec").unwrap().rows[0][0],
                Value::Int64(4_000)
            );
            assert_eq!(
                db2.execute_sql("SELECT body FROM brec WHERE id = 2500").unwrap().rows[0][0],
                Value::Text("batch_row_2500".into())
            );
        }

        cleanup(&path);
        cleanup(&snap);
    }
}

#[test]
fn mvcc_concurrent_hotspot_rollback_never_hides_live_rows() {
    let path = temp_db("mvcc_hotspot_rb");
    {
        let opts = DatabaseOptions {
            buffer_pool_pages: 512,
            sync_mode: SyncMode::Normal,
            wal_checkpoint_threshold_bytes: 0,
            ..DatabaseOptions::default()
        };
        let db = Arc::new(Database::open(&path, opts).unwrap());
        {
            let mut c = Connection::new(db.clone());
            c.execute_sql("CREATE TABLE acct (id BIGINT PRIMARY KEY, bal BIGINT NOT NULL)")
                .unwrap();
            let ins = db.prepare("INSERT INTO acct VALUES ($1, $2)").unwrap();
            c.begin().unwrap();
            for id in 1..=16i64 {
                c.execute_prepared(&ins, &[Value::Int64(id), Value::Int64(10_000)])
                    .unwrap();
            }
            c.commit().unwrap();
        }

        let sel = Arc::new(db.prepare("SELECT bal FROM acct WHERE id = $1").unwrap());
        let upd = Arc::new(db.prepare("UPDATE acct SET bal = $1 WHERE id = $2").unwrap());
        let barrier = Arc::new(std::sync::Barrier::new(8));

        let mut handles = Vec::new();
        for w in 0..8usize {
            let db_c = db.clone();
            let sel_c = sel.clone();
            let upd_c = upd.clone();
            let bar = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let mut conn = Connection::new(db_c);
                let mut state = 0x1234_5678u64 ^ ((w as u64 + 1) * 0x9E37_79B9);
                let mut next = || -> i64 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    1 + (state % 6) as i64 // intense 6-account hotspot!
                };
                bar.wait();
                for _ in 0..80 {
                    let a = next();
                    let mut b = next();
                    if b == a {
                        b = (a % 6) + 1;
                    }
                    let (id1, id2) = if a < b { (a, b) } else { (b, a) };
                    loop {
                        let res = (|| -> dovetail_common::Result<()> {
                            conn.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ")?;
                            let r1 = conn.execute_prepared(&sel_c, &[Value::Int64(id1)])?;
                            let r2 = conn.execute_prepared(&sel_c, &[Value::Int64(id2)])?;
                            assert_eq!(r1.rows.len(), 1, "live row id={} vanished during rollback!", id1);
                            assert_eq!(r2.rows.len(), 1, "live row id={} vanished during rollback!", id2);
                            let Value::Int64(b1) = r1.rows[0][0] else { unreachable!() };
                            let Value::Int64(b2) = r2.rows[0][0] else { unreachable!() };
                            conn.execute_prepared(&upd_c, &[Value::Int64(b1 - 7), Value::Int64(id1)])?;
                            conn.execute_prepared(&upd_c, &[Value::Int64(b2 + 7), Value::Int64(id2)])?;
                            conn.commit()
                        })();
                        match res {
                            Ok(()) => break,
                            Err(_) => {
                                let _ = conn.rollback();
                                std::thread::yield_now();
                            }
                        }
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let chk = db.execute_sql("SELECT COUNT(*), SUM(bal)::BIGINT FROM acct").unwrap();
        assert_eq!(chk.rows[0][0], Value::Int64(16));
        assert_eq!(chk.rows[0][1], Value::Int64(160_000));
        assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    }
    cleanup(&path);
}

#[test]
fn gin_fts_batched_txn_ryow_savepoint_rollback() {
    let path = temp_db("gin_fts_batch_txn");
    {
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql(
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, meta JSONB NOT NULL, body TEXT NOT NULL)",
        )
        .unwrap();
        conn.execute_sql("CREATE INDEX idx_m ON docs USING GIN (meta)").unwrap();
        conn.execute_sql("CREATE INDEX idx_b ON docs USING FTS (body)").unwrap();

        // 1. Batch insert + same-pk update + delete inside one txn, plus RYOW + SAVEPOINT rollback
        conn.begin().unwrap();
        conn.execute_sql(
            r#"INSERT INTO docs VALUES (1, '{"city":"Istanbul","tier":"vip"}', 'dovetail engine alpha')"#,
        )
        .unwrap();
        conn.execute_sql(
            r#"INSERT INTO docs VALUES (2, '{"city":"Ankara","tier":"std"}', 'dovetail storage beta')"#,
        )
        .unwrap();
        // Same-pk insert then delete before flush -> net no-op
        conn.execute_sql(
            r#"INSERT INTO docs VALUES (3, '{"city":"Istanbul","tier":"vip"}', 'dovetail ghost')"#,
        )
        .unwrap();
        conn.execute_sql("DELETE FROM docs WHERE id = 3").unwrap();

        // Savepoint before mid-txn SELECT (pending buffer not yet flushed)
        conn.savepoint("sp1").unwrap();
        conn.execute_sql(
            r#"UPDATE docs SET meta = '{"city":"Izmir","tier":"vip"}', body = 'dovetail izmir gamma' WHERE id = 1"#,
        )
        .unwrap();
        // Read-your-own-writes triggers flush_pending_gin_fts()!
        let r1 = conn
            .execute_sql(r#"SELECT id FROM docs WHERE meta @> '{"city":"Izmir"}'"#)
            .unwrap();
        assert_eq!(r1.rows.len(), 1);
        assert_eq!(r1.rows[0][0], Value::Int64(1));
        let f1 = conn
            .execute_sql("SELECT id FROM docs WHERE fts_match(body, 'izmir')")
            .unwrap();
        assert_eq!(f1.rows.len(), 1);
        assert_eq!(f1.rows[0][0], Value::Int64(1));

        // Additional post-flush mutation (pending again) before ROLLBACK TO sp1
        conn.execute_sql(
            r#"UPDATE docs SET meta = '{"city":"Bursa","tier":"vip"}', body = 'dovetail bursa delta' WHERE id = 1"#,
        )
        .unwrap();
        conn.rollback_to_savepoint("sp1").unwrap();

        // After ROLLBACK TO sp1, id=1 must be back to Istanbul/alpha in BOTH GIN and FTS!
        let r_ist = conn
            .execute_sql(r#"SELECT id FROM docs WHERE meta @> '{"city":"Istanbul"}'"#)
            .unwrap();
        assert_eq!(r_ist.rows.len(), 1);
        assert_eq!(r_ist.rows[0][0], Value::Int64(1));
        assert!(conn
            .execute_sql(r#"SELECT id FROM docs WHERE meta @> '{"city":"Izmir"}'"#)
            .unwrap()
            .rows
            .is_empty());
        assert!(conn
            .execute_sql("SELECT id FROM docs WHERE fts_match(body, 'izmir')")
            .unwrap()
            .rows
            .is_empty());
        assert_eq!(
            conn.execute_sql("SELECT id FROM docs WHERE fts_match(body, 'alpha')")
                .unwrap()
                .rows
                .len(),
            1
        );
        conn.commit().unwrap();

        // 2. Full ROLLBACK without any mid-txn SELECT (pending never flushed!)
        conn.begin().unwrap();
        conn.execute_sql(
            r#"INSERT INTO docs VALUES (99, '{"city":"Istanbul","tier":"vip"}', 'dovetail rolledback')"#,
        )
        .unwrap();
        conn.execute_sql("DELETE FROM docs WHERE id = 2").unwrap();
        conn.rollback().unwrap();

        assert_eq!(
            conn.execute_sql(r#"SELECT id FROM docs WHERE meta @> '{"city":"Istanbul"}'"#)
                .unwrap()
                .rows
                .len(),
            1
        );
        assert_eq!(
            conn.execute_sql("SELECT id FROM docs WHERE fts_match(body, 'beta')")
                .unwrap()
                .rows
                .len(),
            1
        );
        assert!(conn
            .execute_sql("SELECT id FROM docs WHERE fts_match(body, 'rolledback')")
            .unwrap()
            .rows
            .is_empty());

        db.checkpoint().unwrap();
        assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    }
    cleanup(&path);
}

#[test]
fn key17_secondary_index_prefix_boundaries_and_compaction() {
    let path = temp_db("key17_idx");
    {
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql(
            "CREATE TABLE k17 (id BIGINT PRIMARY KEY, val BIGINT NOT NULL, score DOUBLE NOT NULL)",
        )
        .unwrap();
        conn.execute_sql("CREATE INDEX idx_k17_val ON k17 (val)").unwrap();
        conn.execute_sql("CREATE INDEX idx_k17_score ON k17 (score)").unwrap();

        let ins = db.prepare("INSERT INTO k17 VALUES ($1, $2, $3)").unwrap();
        conn.begin().unwrap();
        // Mix 5-byte prefix regimes: huge negative, small negative, 0..3000, and > 2^32!
        for i in 1..=4_500i64 {
            let val = match i % 4 {
                0 => -5_000_000_000i64 - i,
                1 => -i,
                2 => i,
                _ => 5_000_000_000i64 + i,
            };
            let score = (val as f64) * 0.25;
            conn.execute_prepared(&ins, &[Value::Int64(i), Value::Int64(val), Value::Float64(score)])
                .unwrap();
        }
        conn.commit().unwrap();

        // Range scan across prefix boundaries + delete + update
        let r_mid = conn
            .execute_sql("SELECT COUNT(*) FROM k17 WHERE val >= -500 AND val <= 500")
            .unwrap();
        assert_eq!(r_mid.rows[0][0], Value::Int64(250));
        let r_hi = conn
            .execute_sql("SELECT COUNT(*) FROM k17 WHERE val > 5000004000")
            .unwrap();
        assert_eq!(r_hi.rows[0][0], Value::Int64(125));

        conn.begin().unwrap();
        conn.execute_sql("DELETE FROM k17 WHERE id <= 1500").unwrap();
        conn.commit().unwrap();
        db.checkpoint().unwrap();
        assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    }
    // Reopen from disk and verify persistent KEY17 leaves!
    {
        let db = Database::open(&path, DatabaseOptions::default()).unwrap();
        assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
        let cnt = db
            .execute_sql("SELECT COUNT(*) FROM k17 WHERE val > 5000000000")
            .unwrap();
        assert_eq!(cnt.rows[0][0], Value::Int64(750));
    }
    cleanup(&path);
}
