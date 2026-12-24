//! Regression tests for P1 optimizations:
//! - Pipelined 3-table star JOIN + GROUP BY with arithmetic expressions (`SUM(o.qty * p.price)`),
//!   both `Int64` and `Float64`, and SQL NULL propagation.
//! - Bulk `UPDATE` / `DELETE` churn (both autocommit `Database` and explicit `Connection` txn),
//!   verifying exact results, `RETURNING`, rollback atomicity, reopen durability, and `integrity_check`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

fn temp_db_path(tag: &str) -> std::path::PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "dovetail_p1_opt_{}_{}_{}",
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
fn pipelined_star_join_arithmetic_agg_int_float_and_nulls() {
    let path = temp_db_path("star_join_expr");
    let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
    let mut conn = Connection::new(db.clone());

    conn.execute_sql("CREATE TABLE pg_customers (id BIGINT PRIMARY KEY, region TEXT)")
        .unwrap();
    conn.execute_sql("CREATE TABLE pg_products (id BIGINT PRIMARY KEY, cat TEXT, price BIGINT, weight DOUBLE PRECISION)")
        .unwrap();
    conn.execute_sql("CREATE TABLE pg_orders (id BIGINT PRIMARY KEY, cid BIGINT, pid BIGINT, qty BIGINT)")
        .unwrap();

    conn.begin().unwrap();
    for c in 1..=20i64 {
        let region = if c == 20 {
            "NULL".to_string()
        } else {
            format!("'R{}'", c % 4)
        };
        conn.execute_sql(&format!("INSERT INTO pg_customers VALUES ({}, {})", c, region))
            .unwrap();
    }
    for p in 1..=10i64 {
        let price = if p == 10 {
            "NULL".to_string()
        } else {
            format!("{}", p * 100)
        };
        let weight = format!("{:.2}", p as f64 * 1.5);
        conn.execute_sql(&format!(
            "INSERT INTO pg_products VALUES ({}, 'C{}', {}, {})",
            p,
            p % 3,
            price,
            weight
        ))
        .unwrap();
    }
    let mut id = 1i64;
    for cid in 1..=20i64 {
        for pid in 1..=10i64 {
            let qty = ((cid + pid) % 5) + 1;
            conn.execute_sql(&format!(
                "INSERT INTO pg_orders VALUES ({}, {}, {}, {})",
                id, cid, pid, qty
            ))
            .unwrap();
            id += 1;
        }
    }
    conn.commit().unwrap();

    // 1. Exact `#11 join_3table_50k` shape: `SUM(o.qty * p.price)` + `SUM(o.qty * p.weight)`
    // Compare pipelined result against forced non-pipelined query (via `HAVING COUNT(*) >= 0`)!
    let fast = db
        .execute_sql(
            "SELECT c.region, p.cat, COUNT(*), SUM(o.qty * p.price), SUM(o.qty * p.weight) \
             FROM pg_orders o \
             JOIN pg_customers c ON o.cid = c.id \
             JOIN pg_products p ON o.pid = p.id \
             GROUP BY c.region, p.cat \
             ORDER BY c.region ASC, p.cat ASC",
        )
        .unwrap();

    let reference = db
        .execute_sql(
            "SELECT c.region, p.cat, COUNT(*), SUM(o.qty * p.price), SUM(o.qty * p.weight) \
             FROM pg_orders o \
             JOIN pg_customers c ON o.cid = c.id \
             JOIN pg_products p ON o.pid = p.id \
             GROUP BY c.region, p.cat \
             HAVING COUNT(*) >= 0 \
             ORDER BY c.region ASC, p.cat ASC",
        )
        .unwrap();

    assert_eq!(fast.rows.len(), reference.rows.len());
    assert!(
        fast.rows.iter().any(|r| r[0] == Value::Null),
        "NULL region group must be preserved distinctly"
    );
    for (fr, rr) in fast.rows.iter().zip(reference.rows.iter()) {
        assert_eq!(fr[0], rr[0]);
        assert_eq!(fr[1], rr[1]);
        assert_eq!(fr[2], rr[2]);
        assert_eq!(fr[3], rr[3]);
        match (&fr[4], &rr[4]) {
            (Value::Float64(a), Value::Float64(b)) => {
                assert!((a - b).abs() < 1e-6, "float sum mismatch: {} vs {}", a, b);
            }
            (a, b) => assert_eq!(a, b),
        }
    }

    // 2. Empty result global aggregate via pipelined path
    let empty_agg = db
        .execute_sql(
            "SELECT COUNT(*), SUM(o.qty * p.price) \
             FROM pg_orders o \
             JOIN pg_products p ON o.pid = p.id \
             WHERE o.qty > 999",
        )
        .unwrap();
    assert_eq!(empty_agg.rows.len(), 1);
    assert_eq!(empty_agg.rows[0][0], Value::Int64(0));
    assert_eq!(empty_agg.rows[0][1], Value::Null);

    drop(conn);
    drop(db);
    cleanup_db(&path);
}

#[test]
fn bulk_update_delete_churn_autocommit_and_explicit_txn_consistency() {
    let path = temp_db_path("bulk_churn");
    let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
    let mut conn = Connection::new(db.clone());

    conn.execute_sql("CREATE TABLE churn (id BIGINT PRIMARY KEY, val BIGINT, body TEXT)")
        .unwrap();
    let ins = db.prepare("INSERT INTO churn VALUES ($1, $2, $3)").unwrap();
    conn.begin().unwrap();
    for id in 1..=5_000i64 {
        conn.execute_prepared(
            &ins,
            &[
                Value::Int64(id),
                Value::Int64(id % 100),
                Value::Text(format!("row_{:05}", id)),
            ],
        )
        .unwrap();
    }
    conn.commit().unwrap();

    // Autocommit bulk UPDATE (exercises Transaction::commit batch WAL + zero-clone exec_update)
    let u1 = conn
        .execute_sql("UPDATE churn SET val = val + 7, body = 'updated_longer_text_payload' WHERE id <= 2500")
        .unwrap();
    assert_eq!(u1.rows_affected, 2500);

    // Autocommit bulk DELETE (PK range fast path)
    let d1 = conn
        .execute_sql("DELETE FROM churn WHERE id > 4000")
        .unwrap();
    assert_eq!(d1.rows_affected, 1000);

    // Explicit txn bulk UPDATE + DELETE + RETURNING + COMMIT
    conn.begin().unwrap();
    let u2 = conn
        .execute_sql("UPDATE churn SET val = val + 3 WHERE id > 2500 AND id <= 3000")
        .unwrap();
    assert_eq!(u2.rows_affected, 500);

    let d2 = conn
        .execute_sql("DELETE FROM churn WHERE id > 3500")
        .unwrap();
    assert_eq!(d2.rows_affected, 500);

    let ret = conn
        .execute_sql("UPDATE churn SET val = val + 1 WHERE id <= 5 RETURNING id, val")
        .unwrap();
    assert_eq!(ret.rows.len(), 5);
    conn.commit().unwrap();

    // Explicit txn bulk UPDATE + DELETE + ROLLBACK (must restore exact state!)
    conn.begin().unwrap();
    assert_eq!(
        conn.execute_sql("UPDATE churn SET val = -999 WHERE id <= 1000")
            .unwrap()
            .rows_affected,
        1000
    );
    assert_eq!(
        conn.execute_sql("DELETE FROM churn WHERE id > 2000")
            .unwrap()
            .rows_affected,
        1500
    );
    conn.rollback().unwrap();

    let expected_cnt = 3500i64;
    let mut expected_sum = 0i64;
    for id in 1..=3500i64 {
        let mut v = id % 100;
        if id <= 2500 {
            v += 7;
        }
        if id > 2500 && id <= 3000 {
            v += 3;
        }
        if id <= 5 {
            v += 1;
        }
        expected_sum += v;
    }

    let check = conn
        .execute_sql("SELECT COUNT(*), SUM(val)::BIGINT FROM churn")
        .unwrap();
    assert_eq!(check.rows[0][0], Value::Int64(expected_cnt));
    assert_eq!(check.rows[0][1], Value::Int64(expected_sum));
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);

    drop(conn);
    drop(db);

    // Reopen durability check (replays Transaction BatchOps WAL!)
    let db2 = Database::open(&path, DatabaseOptions::default()).unwrap();
    assert_eq!(db2.verify_integrity(false), vec!["ok".to_string()]);
    let check2 = db2
        .execute_sql("SELECT COUNT(*), SUM(val)::BIGINT FROM churn")
        .unwrap();
    assert_eq!(check2.rows[0][0], Value::Int64(expected_cnt));
    assert_eq!(check2.rows[0][1], Value::Int64(expected_sum));
    drop(db2);
    cleanup_db(&path);
}
