//! Deterministic concurrent write-atomicity regression tests (P0 — Correctness).
//!
//! Covers:
//! - Autocommit `UPDATE` (both `Connection` and `&Database`) hot-key read-modify-write atomicity
//! - Prepared `UPDATE` (`SET val = val + 1` and `fast_pk_update` `SET val = $1 WHERE id = $2`)
//! - `UPDATE ... RETURNING` monotonic sequence with zero duplicates / zero lost updates
//! - Concurrent `DELETE` / `DELETE ... RETURNING` and `UPDATE` vs `DELETE` (no ghost deletes, no resurrection)
//! - Concurrent `UPSERT` (`ON CONFLICT (id) DO UPDATE` & `ON CONFLICT DO NOTHING`)
//! - Exact `SUM(val)` AND exact per-key `(id, val)` verification + reopen + `integrity_check`
//! - Non-global fine-grained per-row locking (disjoint keys never conflict)

use std::collections::HashSet;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

use dovetail_common::{DovetailError, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};

fn temp_db_path(tag: &str) -> std::path::PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "dovetail_atomicity_{}_{}_{}",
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

fn open_db(path: &std::path::Path) -> Arc<Database> {
    Arc::new(Database::open(path, DatabaseOptions::default()).unwrap())
}

fn assert_integrity_ok(db: &Database) {
    let r = db.execute_sql("PRAGMA integrity_check").unwrap();
    assert_eq!(r.rows[0][0], Value::Text("ok".into()));
}

#[test]
fn autocommit_update_connection_zero_lost_updates_per_key_and_reopen() {
    let path = temp_db_path("upd_conn");
    let db = open_db(&path);
    const NUM_KEYS: usize = 8;
    const THREADS: usize = 8;
    const ITERS_PER_THREAD: usize = 60;

    db.execute_sql("CREATE TABLE counters (id INTEGER PRIMARY KEY, val INTEGER)")
        .unwrap();
    for k in 1..=NUM_KEYS as i64 {
        db.execute_sql(&format!("INSERT INTO counters VALUES ({}, 0)", k))
            .unwrap();
    }

    let expected: Arc<Vec<AtomicI64>> =
        Arc::new((0..NUM_KEYS).map(|_| AtomicI64::new(0)).collect());
    let conflicts = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(THREADS));

    let mut handles = Vec::new();
    for tid in 0..THREADS {
        let db = db.clone();
        let expected = expected.clone();
        let conflicts = conflicts.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let mut conn = Connection::new(db);
            barrier.wait();
            for step in 0..ITERS_PER_THREAD {
                // Deliberately contend on overlapping hot keys
                let key_idx = (tid + step) % NUM_KEYS;
                let pk = (key_idx + 1) as i64;
                loop {
                    match conn.execute_sql(&format!(
                        "UPDATE counters SET val = val + 1 WHERE id = {}",
                        pk
                    )) {
                        Ok(res) => {
                            assert_eq!(res.rows_affected, 1);
                            expected[key_idx].fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        Err(e) if e.sqlstate() == "40001" => {
                            conflicts.fetch_add(1, Ordering::Relaxed);
                            thread::yield_now();
                        }
                        Err(e) => panic!("Unexpected error during autocommit UPDATE: {:?}", e),
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    // Verify both SUM(val) AND exact per-key values BEFORE reopen
    let expected_sum: i64 = expected.iter().map(|a| a.load(Ordering::Relaxed)).sum();
    assert_eq!(expected_sum, (THREADS * ITERS_PER_THREAD) as i64);
    let sum_res = db
        .execute_sql("SELECT SUM(val) FROM counters")
        .unwrap();
    assert_eq!(sum_res.rows[0][0], Value::Int64(expected_sum));

    let rows = db
        .execute_sql("SELECT id, val FROM counters ORDER BY id")
        .unwrap();
    assert_eq!(rows.rows.len(), NUM_KEYS);
    for (idx, row) in rows.rows.iter().enumerate() {
        let exp = expected[idx].load(Ordering::Relaxed);
        assert_eq!(row[0], Value::Int64((idx + 1) as i64));
        assert_eq!(
            row[1],
            Value::Int64(exp),
            "Per-key mismatch on id={}",
            idx + 1
        );
    }

    assert_integrity_ok(&db);
    drop(db);

    // Reopen and re-verify exact per-key durability + integrity_check
    let db2 = open_db(&path);
    assert_integrity_ok(&db2);
    let rows2 = db2
        .execute_sql("SELECT id, val FROM counters ORDER BY id")
        .unwrap();
    assert_eq!(rows2.rows.len(), NUM_KEYS);
    for (idx, row) in rows2.rows.iter().enumerate() {
        let exp = expected[idx].load(Ordering::Relaxed);
        assert_eq!(row[1], Value::Int64(exp));
    }
    drop(db2);
    cleanup_db(&path);
}

#[test]
fn autocommit_update_direct_database_zero_lost_updates_per_key() {
    let path = temp_db_path("upd_db");
    let db = open_db(&path);
    const NUM_KEYS: usize = 4;
    const THREADS: usize = 6;
    const ITERS_PER_THREAD: usize = 50;

    db.execute_sql("CREATE TABLE direct_cnt (id INTEGER PRIMARY KEY, val INTEGER)")
        .unwrap();
    for k in 1..=NUM_KEYS as i64 {
        db.execute_sql(&format!("INSERT INTO direct_cnt VALUES ({}, 0)", k))
            .unwrap();
    }

    let expected: Arc<Vec<AtomicI64>> =
        Arc::new((0..NUM_KEYS).map(|_| AtomicI64::new(0)).collect());
    let barrier = Arc::new(Barrier::new(THREADS));

    let mut handles = Vec::new();
    for tid in 0..THREADS {
        let db = db.clone();
        let expected = expected.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            for step in 0..ITERS_PER_THREAD {
                let key_idx = (tid + step) % NUM_KEYS;
                let pk = (key_idx + 1) as i64;
                loop {
                    match db.execute_sql(&format!(
                        "UPDATE direct_cnt SET val = val + 1 WHERE id = {}",
                        pk
                    )) {
                        Ok(res) => {
                            assert_eq!(res.rows_affected, 1);
                            expected[key_idx].fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        Err(e) if e.sqlstate() == "40001" => thread::yield_now(),
                        Err(e) => panic!("Unexpected error on direct Database UPDATE: {:?}", e),
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let rows = db
        .execute_sql("SELECT id, val FROM direct_cnt ORDER BY id")
        .unwrap();
    let mut sum = 0i64;
    for (idx, row) in rows.rows.iter().enumerate() {
        let exp = expected[idx].load(Ordering::Relaxed);
        assert_eq!(row[1], Value::Int64(exp));
        sum += exp;
    }
    assert_eq!(sum, (THREADS * ITERS_PER_THREAD) as i64);
    assert_integrity_ok(&db);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn prepared_update_and_fast_pk_update_atomicity() {
    let path = temp_db_path("prep_upd");
    let db = open_db(&path);
    const THREADS: usize = 6;
    const ITERS: usize = 40;

    db.execute_sql("CREATE TABLE prep_t (id INTEGER PRIMARY KEY, val INTEGER)")
        .unwrap();
    db.execute_sql("INSERT INTO prep_t VALUES (1, 0), (2, 0)")
        .unwrap();

    // 1. Prepared expression UPDATE (`SET val = val + 1 WHERE id = $1`)
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let db = db.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let mut conn = Connection::new(db);
            let stmt = conn
                .prepare("UPDATE prep_t SET val = val + 1 WHERE id = $1")
                .unwrap();
            barrier.wait();
            for _ in 0..ITERS {
                loop {
                    match conn.execute_prepared(&stmt, &[Value::Int64(1)]) {
                        Ok(r) => {
                            assert_eq!(r.rows_affected, 1);
                            break;
                        }
                        Err(e) if e.sqlstate() == "40001" => thread::yield_now(),
                        Err(e) => panic!("Unexpected prepared UPDATE error: {:?}", e),
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let r = db.execute_sql("SELECT val FROM prep_t WHERE id = 1").unwrap();
    assert_eq!(r.rows[0][0], Value::Int64((THREADS * ITERS) as i64));

    // 2. Prepared `fast_pk_update` (`SET val = $1 WHERE id = $2`) MUST respect active explicit txn lock
    let mut c1 = Connection::new(db.clone());
    let mut c2 = Connection::new(db.clone());
    let fast_stmt = c2.prepare("UPDATE prep_t SET val = $1 WHERE id = $2").unwrap();

    c1.begin().unwrap();
    c1.execute_sql("UPDATE prep_t SET val = 777 WHERE id = 2")
        .unwrap();

    // Autocommit fast_pk_update on locked row id=2 MUST fail with TxnAborted (40001), NOT overwrite!
    let err = c2
        .execute_prepared(&fast_stmt, &[Value::Int64(999), Value::Int64(2)])
        .unwrap_err();
    assert!(
        err.sqlstate() == "40001",
        "Expected TxnAborted on locked row for autocommit fast_pk_update, got {:?}",
        err
    );
    assert!(!c2.in_transaction(), "Failed autocommit fast_pk_update must clean up active txn");

    c1.commit().unwrap();
    let v2 = db.execute_sql("SELECT val FROM prep_t WHERE id = 2").unwrap();
    assert_eq!(v2.rows[0][0], Value::Int64(777));

    // After commit, autocommit fast_pk_update succeeds cleanly
    let ok = c2
        .execute_prepared(&fast_stmt, &[Value::Int64(888), Value::Int64(2)])
        .unwrap();
    assert_eq!(ok.rows_affected, 1);
    let v2_after = db.execute_sql("SELECT val FROM prep_t WHERE id = 2").unwrap();
    assert_eq!(v2_after.rows[0][0], Value::Int64(888));

    assert_integrity_ok(&db);
    drop(c1);
    drop(c2);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn update_returning_concurrent_sequence_is_exact_and_gapless() {
    let path = temp_db_path("upd_ret");
    let db = open_db(&path);
    const THREADS: usize = 6;
    const ITERS: usize = 40;

    db.execute_sql("CREATE TABLE seq_t (id INTEGER PRIMARY KEY, val INTEGER)")
        .unwrap();
    db.execute_sql("INSERT INTO seq_t VALUES (1, 0)").unwrap();

    let returned = Arc::new(Mutex::new(Vec::<i64>::new()));
    let barrier = Arc::new(Barrier::new(THREADS));

    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let db = db.clone();
        let returned = returned.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let mut conn = Connection::new(db);
            barrier.wait();
            for _ in 0..ITERS {
                loop {
                    match conn.execute_sql(
                        "UPDATE seq_t SET val = val + 1 WHERE id = 1 RETURNING val",
                    ) {
                        Ok(res) => {
                            assert_eq!(res.rows.len(), 1);
                            let Value::Int64(v) = res.rows[0][0] else {
                                panic!("Expected Int64 RETURNING value");
                            };
                            returned.lock().unwrap().push(v);
                            break;
                        }
                        Err(e) if e.sqlstate() == "40001" => thread::yield_now(),
                        Err(e) => panic!("Unexpected UPDATE RETURNING error: {:?}", e),
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let mut vals = returned.lock().unwrap().clone();
    vals.sort_unstable();
    let total = (THREADS * ITERS) as i64;
    let expected_seq: Vec<i64> = (1..=total).collect();
    assert_eq!(
        vals, expected_seq,
        "UPDATE RETURNING must yield exact gapless 1..=N sequence with zero duplicates"
    );
    let final_val = db.execute_sql("SELECT val FROM seq_t WHERE id = 1").unwrap();
    assert_eq!(final_val.rows[0][0], Value::Int64(total));
    assert_integrity_ok(&db);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn concurrent_delete_returning_and_update_vs_delete_atomicity() {
    let path = temp_db_path("del_atom");
    let db = open_db(&path);
    const NUM_ROWS: i64 = 120;
    const THREADS: usize = 6;

    db.execute_sql("CREATE TABLE del_t (id INTEGER PRIMARY KEY, val INTEGER)")
        .unwrap();
    for id in 1..=NUM_ROWS {
        db.execute_sql(&format!("INSERT INTO del_t VALUES ({}, 10)", id))
            .unwrap();
    }

    // 1. All threads race to DELETE the exact same keys with RETURNING id
    let deleted_ids = Arc::new(Mutex::new(Vec::<i64>::new()));
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let db = db.clone();
        let deleted_ids = deleted_ids.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let mut conn = Connection::new(db);
            barrier.wait();
            for id in 1..=NUM_ROWS {
                loop {
                    match conn.execute_sql(&format!(
                        "DELETE FROM del_t WHERE id = {} RETURNING id",
                        id
                    )) {
                        Ok(res) => {
                            for row in res.rows {
                                if let Value::Int64(pk) = row[0] {
                                    deleted_ids.lock().unwrap().push(pk);
                                }
                            }
                            break;
                        }
                        Err(e) if e.sqlstate() == "40001" => thread::yield_now(),
                        Err(e) => panic!("Unexpected DELETE error: {:?}", e),
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let ids = deleted_ids.lock().unwrap().clone();
    let unique_ids: HashSet<i64> = ids.iter().copied().collect();
    assert_eq!(
        ids.len(),
        NUM_ROWS as usize,
        "Each row must be deleted by exactly ONE transaction (no double deletes)"
    );
    assert_eq!(unique_ids.len(), NUM_ROWS as usize);
    let rem = db.execute_sql("SELECT COUNT(*) FROM del_t").unwrap();
    assert_eq!(rem.rows[0][0], Value::Int64(0));

    // 2. Deterministic UPDATE vs DELETE First-Committer-Wins (no row resurrection!)
    db.execute_sql("INSERT INTO del_t VALUES (500, 1)").unwrap();
    let mut c_upd = Connection::new(db.clone());
    let mut c_del = Connection::new(db.clone());

    c_upd.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    // c_upd reads row 500 at its snapshot
    let seen = c_upd
        .execute_sql("SELECT val FROM del_t WHERE id = 500")
        .unwrap();
    assert_eq!(seen.rows[0][0], Value::Int64(1));

    // c_del autocommit deletes row 500 and commits while c_upd is still open!
    let del_res = c_del
        .execute_sql("DELETE FROM del_t WHERE id = 500")
        .unwrap();
    assert_eq!(del_res.rows_affected, 1);

    // c_upd tries to UPDATE row 500 -> MUST fail with TxnAborted (40001), NOT resurrect it!
    let upd_err = c_upd
        .execute_sql("UPDATE del_t SET val = 2 WHERE id = 500")
        .unwrap_err();
    assert!(
        upd_err.sqlstate() == "40001",
        "UPDATE after concurrent DELETE must abort with FCW, got {:?}",
        upd_err
    );
    c_upd.rollback().unwrap();

    let after = db.execute_sql("SELECT COUNT(*) FROM del_t WHERE id = 500").unwrap();
    assert_eq!(after.rows[0][0], Value::Int64(0), "Deleted row must NOT be resurrected");
    assert_integrity_ok(&db);
    drop(c_upd);
    drop(c_del);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn concurrent_upsert_on_conflict_do_update_and_do_nothing_atomicity() {
    let path = temp_db_path("upsert_atom");
    let db = open_db(&path);
    const NUM_KEYS: usize = 8;
    const THREADS: usize = 6;
    const ITERS: usize = 40;

    db.execute_sql("CREATE TABLE ups_t (id INTEGER PRIMARY KEY, val INTEGER)")
        .unwrap();

    let expected: Arc<Vec<AtomicI64>> =
        Arc::new((0..NUM_KEYS).map(|_| AtomicI64::new(0)).collect());
    let barrier = Arc::new(Barrier::new(THREADS));

    // Keys do NOT exist initially -> tests BOTH racing-new-key AND racing-existing-key UPSERT!
    let mut handles = Vec::new();
    for tid in 0..THREADS {
        let db = db.clone();
        let expected = expected.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let mut conn = Connection::new(db);
            barrier.wait();
            for step in 0..ITERS {
                let key_idx = (tid + step) % NUM_KEYS;
                let pk = (key_idx + 1) as i64;
                loop {
                    match conn.execute_sql(&format!(
                        "INSERT INTO ups_t VALUES ({}, 1) ON CONFLICT (id) DO UPDATE SET val = ups_t.val + EXCLUDED.val",
                        pk
                    )) {
                        Ok(_) => {
                            expected[key_idx].fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        Err(e) if e.sqlstate() == "40001" => thread::yield_now(),
                        Err(e) => panic!("Unexpected UPSERT error on id={}: {:?}", pk, e),
                    }
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let expected_sum: i64 = expected.iter().map(|a| a.load(Ordering::Relaxed)).sum();
    assert_eq!(expected_sum, (THREADS * ITERS) as i64);
    let rows = db
        .execute_sql("SELECT id, val FROM ups_t ORDER BY id")
        .unwrap();
    assert_eq!(rows.rows.len(), NUM_KEYS);
    for (idx, row) in rows.rows.iter().enumerate() {
        let exp = expected[idx].load(Ordering::Relaxed);
        assert_eq!(row[0], Value::Int64((idx + 1) as i64));
        assert_eq!(
            row[1],
            Value::Int64(exp),
            "Per-key UPSERT mismatch on id={}",
            idx + 1
        );
    }

    // ON CONFLICT DO NOTHING concurrent race on fresh keys
    db.execute_sql("CREATE TABLE donothing_t (id INTEGER PRIMARY KEY, val INTEGER)")
        .unwrap();
    let barrier2 = Arc::new(Barrier::new(THREADS));
    let mut handles2 = Vec::new();
    for tid in 0..THREADS {
        let db = db.clone();
        let barrier2 = barrier2.clone();
        handles2.push(thread::spawn(move || {
            let mut conn = Connection::new(db);
            barrier2.wait();
            for pk in 1..=20i64 {
                loop {
                    match conn.execute_sql(&format!(
                        "INSERT INTO donothing_t VALUES ({}, {}) ON CONFLICT (id) DO NOTHING",
                        pk, tid
                    )) {
                        Ok(_) => break,
                        Err(e) if e.sqlstate() == "40001" => thread::yield_now(),
                        Err(e) => panic!("Unexpected DO NOTHING error: {:?}", e),
                    }
                }
            }
        }));
    }
    for h in handles2 {
        h.join().unwrap();
    }
    let cnt = db.execute_sql("SELECT COUNT(*) FROM donothing_t").unwrap();
    assert_eq!(cnt.rows[0][0], Value::Int64(20));

    assert_integrity_ok(&db);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn disjoint_keys_update_concurrently_without_global_lock_conflicts() {
    let path = temp_db_path("disjoint_upd");
    let db = open_db(&path);
    const THREADS: usize = 8;
    const ITERS: usize = 50;

    db.execute_sql("CREATE TABLE disj (id INTEGER PRIMARY KEY, val INTEGER)")
        .unwrap();
    for id in 1..=THREADS as i64 {
        db.execute_sql(&format!("INSERT INTO disj VALUES ({}, 0)", id))
            .unwrap();
    }

    let conflicts = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::new();
    for tid in 0..THREADS {
        let db = db.clone();
        let conflicts = conflicts.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            let mut conn = Connection::new(db);
            let my_pk = (tid + 1) as i64;
            barrier.wait();
            for _ in 0..ITERS {
                match conn.execute_sql(&format!(
                    "UPDATE disj SET val = val + 1 WHERE id = {}",
                    my_pk
                )) {
                    Ok(r) => assert_eq!(r.rows_affected, 1),
                    Err(e) if e.sqlstate() == "40001" => {
                        conflicts.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => panic!("Unexpected error on disjoint key: {:?}", e),
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(
        conflicts.load(Ordering::Relaxed),
        0,
        "Disjoint keys MUST NOT conflict (fine-grained per-row locking, no global serialization)"
    );
    let rows = db.execute_sql("SELECT id, val FROM disj ORDER BY id").unwrap();
    for (idx, row) in rows.rows.iter().enumerate() {
        assert_eq!(row[0], Value::Int64((idx + 1) as i64));
        assert_eq!(row[1], Value::Int64(ITERS as i64));
    }
    assert_integrity_ok(&db);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn multi_row_update_in_explicit_txn_is_statement_atomic_on_conflict() {
    let path = temp_db_path("stmt_atomic");
    let db = open_db(&path);
    db.execute_sql("CREATE TABLE mrow (id INTEGER PRIMARY KEY, val INTEGER)")
        .unwrap();
    db.execute_sql("INSERT INTO mrow VALUES (1, 10), (2, 20)")
        .unwrap();

    let mut c1 = Connection::new(db.clone());
    let mut c2 = Connection::new(db.clone());

    c1.begin().unwrap();
    // Hold row lock on id=2 in c2
    c2.begin().unwrap();
    c2.execute_sql("UPDATE mrow SET val = 200 WHERE id = 2")
        .unwrap();

    // c1 tries to update BOTH id=1 and id=2; it waits for row 2 in vain -> row 1 MUST also roll back!
    c1.execute_sql("SET lock_timeout = '50ms'").unwrap();
    let err = c1
        .execute_sql("UPDATE mrow SET val = val + 5")
        .unwrap_err();
    assert_eq!(err.sqlstate(), "55P03");

    // Verify c1 still sees id=1 as 10 (statement rolled back atomically)
    let r1 = c1.execute_sql("SELECT val FROM mrow WHERE id = 1").unwrap();
    assert_eq!(r1.rows[0][0], Value::Int64(10));

    c1.rollback().unwrap();
    c2.commit().unwrap();

    let final_rows = db.execute_sql("SELECT id, val FROM mrow ORDER BY id").unwrap();
    assert_eq!(final_rows.rows[0][1], Value::Int64(10));
    assert_eq!(final_rows.rows[1][1], Value::Int64(200));
    assert_integrity_ok(&db);
    drop(c1);
    drop(c2);
    drop(db);
    cleanup_db(&path);
}
