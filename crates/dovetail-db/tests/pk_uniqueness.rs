use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use dovetail_common::{DovetailError, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};

fn temp_db(name: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "dovetail_pk_uniq_{}_{}.dtdb",
        name,
        std::process::id()
    ));
    cleanup(&p);
    p
}

fn cleanup(p: &std::path::Path) {
    for sfx in ["", ".dtwal", ".dtdwb", ".dtspill", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", p.display(), sfx));
    }
}

fn assert_integrity_ok(db: &Database) {
    let res = db.execute_sql("PRAGMA integrity_check;").unwrap();
    assert_eq!(res.rows, vec![vec![Value::Text("ok".into())]]);
}

#[test]
fn pk_uniqueness_normal_on_conflict_upsert_and_prepared() {
    let p = temp_db("basic");
    let db = Arc::new(Database::open(&p, DatabaseOptions::default()).unwrap());
    let mut conn = Connection::new(db.clone());

    conn.execute_sql(
        "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT, qty BIGINT);",
    )
    .unwrap();
    conn.execute_sql("INSERT INTO items VALUES (1, 'orig', 10);").unwrap();

    // 1. Plain autocommit INSERT -> DuplicateKey (23505), existing row untouched
    let err = conn.execute_sql("INSERT INTO items VALUES (1, 'overwrite', 99);");
    assert!(matches!(err, Err(ref e) if e.sqlstate() == "23505"), "got {:?}", err);
    assert_eq!(
        conn.execute_sql("SELECT name, qty FROM items WHERE id = 1;").unwrap().rows,
        vec![vec![Value::Text("orig".into()), Value::Int64(10)]]
    );

    // 2. Prepared statement INSERT (both autocommit and inside explicit txn fast-path!)
    let prep = conn.prepare("INSERT INTO items VALUES ($1, $2, $3);").unwrap();
    let err_p1 = conn.execute_prepared(&prep, &[Value::Int64(1), Value::Text("prep_bad".into()), Value::Int64(50)]);
    assert!(matches!(err_p1, Err(ref e) if e.sqlstate() == "23505"), "got {:?}", err_p1);

    conn.execute_sql("BEGIN;").unwrap();
    let err_p2 = conn.execute_prepared(&prep, &[Value::Int64(1), Value::Text("tx_prep_bad".into()), Value::Int64(60)]);
    assert!(matches!(err_p2, Err(ref e) if e.sqlstate() == "23505"), "got {:?}", err_p2);
    // Literal fast-path 2 inside explicit txn must also fail with DuplicateKey!
    let err_tx_lit = conn.execute_sql("INSERT INTO items VALUES (1, 'tx_lit_bad', 70);");
    assert!(matches!(err_tx_lit, Err(ref e) if e.sqlstate() == "23505"), "got {:?}", err_tx_lit);
    conn.execute_sql("COMMIT;").unwrap();

    assert_eq!(
        conn.execute_sql("SELECT name, qty FROM items WHERE id = 1;").unwrap().rows,
        vec![vec![Value::Text("orig".into()), Value::Int64(10)]]
    );

    // 3. ON CONFLICT DO NOTHING -> existing row unchanged, no error
    conn.execute_sql("INSERT INTO items VALUES (1, 'ignored', 100) ON CONFLICT (id) DO NOTHING;")
        .unwrap();
    assert_eq!(
        conn.execute_sql("SELECT name, qty FROM items WHERE id = 1;").unwrap().rows,
        vec![vec![Value::Text("orig".into()), Value::Int64(10)]]
    );

    // 4. ON CONFLICT DO UPDATE -> specified column updated, others preserved
    conn.execute_sql(
        "INSERT INTO items VALUES (1, 'ignored_name', 25) ON CONFLICT (id) DO UPDATE SET qty = EXCLUDED.qty;",
    )
    .unwrap();
    assert_eq!(
        conn.execute_sql("SELECT name, qty FROM items WHERE id = 1;").unwrap().rows,
        vec![vec![Value::Text("orig".into()), Value::Int64(25)]]
    );

    // 5. Explicit UPSERT (INSERT OR REPLACE) -> overwrites existing row cleanly
    conn.execute_sql("INSERT OR REPLACE INTO items VALUES (1, 'replaced', 77);")
        .unwrap();
    assert_eq!(
        conn.execute_sql("SELECT name, qty FROM items WHERE id = 1;").unwrap().rows,
        vec![vec![Value::Text("replaced".into()), Value::Int64(77)]]
    );

    // 6. Delete then re-insert same PK (both autocommit and inside same explicit txn!)
    conn.execute_sql("DELETE FROM items WHERE id = 1;").unwrap();
    conn.execute_sql("INSERT INTO items VALUES (1, 'reborn', 1);").unwrap();
    conn.execute_sql("BEGIN;").unwrap();
    conn.execute_sql("DELETE FROM items WHERE id = 1;").unwrap();
    conn.execute_sql("INSERT INTO items VALUES (1, 'reborn_in_tx', 2);").unwrap();
    conn.execute_sql("COMMIT;").unwrap();
    assert_eq!(
        conn.execute_sql("SELECT name, qty FROM items WHERE id = 1;").unwrap().rows,
        vec![vec![Value::Text("reborn_in_tx".into()), Value::Int64(2)]]
    );

    assert_integrity_ok(&db);
    drop(conn);
    drop(db);
    cleanup(&p);
}

#[test]
fn pk_uniqueness_multirow_atomicity_indexes_and_reopen_recovery() {
    let p = temp_db("multirow_idx_reopen");
    {
        let db = Arc::new(Database::open(&p, DatabaseOptions::default()).unwrap());
        let mut conn = Connection::new(db.clone());
        conn.execute_sql(
            "CREATE TABLE docs (id BIGINT PRIMARY KEY, tag TEXT, body TEXT, meta JSONB);",
        )
        .unwrap();
        conn.execute_sql("CREATE INDEX idx_docs_tag ON docs (tag);").unwrap();
        conn.execute_sql("CREATE INDEX idx_docs_gin ON docs USING GIN (meta);").unwrap();
        conn.execute_sql("CREATE INDEX idx_docs_fts ON docs USING FTS (body);").unwrap();

        conn.execute_sql(
            "INSERT INTO docs VALUES (1, 'alpha', 'original rust engine', '{\"role\":\"seed\"}');",
        )
        .unwrap();

        // Active MVCC reader snapshot before failed inserts
        let mut reader = Connection::new(db.clone());
        reader.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();

        // 1. Autocommit multi-row INSERT colliding with existing PK 1 -> atomic rollback (row 2 & 3 must NOT exist!)
        let err1 = conn.execute_sql(
            "INSERT INTO docs VALUES \
             (2, 'ghost', 'phantom text', '{\"role\":\"ghost\"}'), \
             (1, 'corrupt', 'bad overwrite', '{\"role\":\"bad\"}'), \
             (3, 'ghost2', 'phantom two', '{\"role\":\"ghost\"}');",
        );
        assert!(matches!(err1, Err(ref e) if e.sqlstate() == "23505"), "got {:?}", err1);

        // 2. Autocommit multi-row INSERT with intra-batch duplicate PK (10, 10) -> atomic rollback!
        let err2 = conn.execute_sql(
            "INSERT INTO docs VALUES \
             (10, 'dup_a', 'first ten', '{\"role\":\"dup\"}'), \
             (10, 'dup_b', 'second ten', '{\"role\":\"dup\"}');",
        );
        assert!(matches!(err2, Err(ref e) if e.sqlstate() == "23505"), "got {:?}", err2);

        // 3. Explicit transaction multi-row INSERT: prior statement (id=50) stays, failed multi-row (id=20, id=1) rolls back atomically!
        conn.execute_sql("BEGIN;").unwrap();
        conn.execute_sql(
            "INSERT INTO docs VALUES (50, 'valid_tx', 'committed row', '{\"role\":\"valid\"}');",
        )
        .unwrap();
        let err3 = conn.execute_sql(
            "INSERT INTO docs VALUES \
             (20, 'partial', 'partial leaked', '{\"role\":\"partial\"}'), \
             (1, 'bad_tx', 'overwrite in tx', '{\"role\":\"bad\"}');",
        );
        assert!(matches!(err3, Err(ref e) if e.sqlstate() == "23505"), "got {:?}", err3);
        // Intra-batch duplicate inside explicit txn
        let err4 = conn.execute_sql(
            "INSERT INTO docs VALUES \
             (30, 't30a', 'thirty a', '{\"role\":\"t30\"}'), \
             (30, 't30b', 'thirty b', '{\"role\":\"t30\"}');",
        );
        assert!(matches!(err4, Err(ref e) if e.sqlstate() == "23505"), "got {:?}", err4);
        conn.execute_sql("COMMIT;").unwrap();

        // Verify MVCC snapshot reader still only saw id=1
        assert_eq!(
            reader.execute_sql("SELECT id, tag FROM docs ORDER BY id;").unwrap().rows,
            vec![vec![Value::Int64(1), Value::Text("alpha".into())]]
        );
        reader.execute_sql("COMMIT;").unwrap();

        // Verify live table + secondary B-Tree + GIN + FTS indexes have ZERO stale/phantom entries!
        assert_eq!(
            conn.execute_sql("SELECT id, tag FROM docs ORDER BY id;").unwrap().rows,
            vec![
                vec![Value::Int64(1), Value::Text("alpha".into())],
                vec![Value::Int64(50), Value::Text("valid_tx".into())],
            ]
        );
        assert!(conn.execute_sql("SELECT id FROM docs WHERE tag = 'ghost';").unwrap().rows.is_empty());
        assert!(conn.execute_sql("SELECT id FROM docs WHERE tag = 'partial';").unwrap().rows.is_empty());
        assert!(conn.execute_sql("SELECT id FROM docs WHERE meta @> '{\"role\":\"bad\"}';").unwrap().rows.is_empty());
        assert!(conn.execute_sql("SELECT id FROM docs WHERE meta @> '{\"role\":\"partial\"}';").unwrap().rows.is_empty());
        assert!(conn.execute_sql("SELECT id FROM docs WHERE fts_match(body, 'phantom');").unwrap().rows.is_empty());
        assert!(conn.execute_sql("SELECT id FROM docs WHERE fts_match(body, 'overwrite');").unwrap().rows.is_empty());
        assert_eq!(
            conn.execute_sql("SELECT id FROM docs WHERE fts_match(body, 'original');").unwrap().rows,
            vec![vec![Value::Int64(1)]]
        );
        assert_integrity_ok(&db);
        // Drop WITHOUT checkpoint to force full WAL replay on reopen!
    }

    // Reopen from WAL (crash-recovery path): existing row 1 must be untouched, zero failed rows replayed!
    {
        let db = Arc::new(Database::open(&p, DatabaseOptions::default()).unwrap());
        assert_eq!(
            db.execute_sql("SELECT id, tag, body FROM docs ORDER BY id;").unwrap().rows,
            vec![
                vec![
                    Value::Int64(1),
                    Value::Text("alpha".into()),
                    Value::Text("original rust engine".into()),
                ],
                vec![
                    Value::Int64(50),
                    Value::Text("valid_tx".into()),
                    Value::Text("committed row".into()),
                ],
            ]
        );
        assert_integrity_ok(&db);
    }
    cleanup(&p);
}

#[test]
fn pk_uniqueness_concurrent_insert_race_exactly_one_winner() {
    let p = temp_db("concurrent_race");
    let db = Arc::new(Database::open(&p, DatabaseOptions::default()).unwrap());
    db.execute_sql("CREATE TABLE race_t (id BIGINT PRIMARY KEY, winner BIGINT);")
        .unwrap();

    // Test 1: 16 threads racing via autocommit INSERT on the EXACT SAME PK across 20 rounds!
    for round in 1..=20i64 {
        let n_threads = 16usize;
        let barrier = Arc::new(Barrier::new(n_threads));
        let winners = Arc::new(AtomicUsize::new(0));
        let mut joins = Vec::with_capacity(n_threads);
        for tid in 0..n_threads {
            let db_c = db.clone();
            let b = barrier.clone();
            let w = winners.clone();
            joins.push(thread::spawn(move || {
                let mut c = Connection::new(db_c);
                b.wait();
                let res = c.execute_sql(&format!(
                    "INSERT INTO race_t VALUES ({}, {});",
                    round, tid
                ));
                match res {
                    Ok(_) => {
                        w.fetch_add(1, Ordering::AcqRel);
                        Some(tid as i64)
                    }
                    Err(e) if matches!(e.sqlstate(), "40001" | "23505") => None,
                    Err(other) => panic!("Unexpected error in autocommit race: {:?}", other),
                }
            }));
        }
        let mut winning_tid = None;
        for j in joins {
            if let Some(t) = j.join().unwrap() {
                assert!(winning_tid.is_none(), "Two threads succeeded for PK {}", round);
                winning_tid = Some(t);
            }
        }
        assert_eq!(winners.load(Ordering::Acquire), 1, "Expected exactly 1 winner for PK {}", round);
        let stored = db
            .execute_sql(&format!("SELECT winner FROM race_t WHERE id = {};", round))
            .unwrap()
            .rows;
        assert_eq!(stored, vec![vec![Value::Int64(winning_tid.unwrap())]]);
    }

    // Test 2: 16 threads racing via explicit BEGIN + prepared INSERT + COMMIT on the EXACT SAME PK across 20 rounds!
    for round in 101..=120i64 {
        let n_threads = 16usize;
        let barrier = Arc::new(Barrier::new(n_threads));
        let winners = Arc::new(AtomicUsize::new(0));
        let mut joins = Vec::with_capacity(n_threads);
        for tid in 0..n_threads {
            let db_c = db.clone();
            let b = barrier.clone();
            let w = winners.clone();
            joins.push(thread::spawn(move || {
                let mut c = Connection::new(db_c);
                let prep = c.prepare("INSERT INTO race_t VALUES ($1, $2);").unwrap();
                b.wait();
                c.execute_sql("BEGIN;").unwrap();
                match c.execute_prepared(&prep, &[Value::Int64(round), Value::Int64(tid as i64)]) {
                    Ok(_) => match c.execute_sql("COMMIT;") {
                        Ok(_) => {
                            w.fetch_add(1, Ordering::AcqRel);
                            Some(tid as i64)
                        }
                        Err(e) if matches!(e.sqlstate(), "40001" | "23505") => {
                            let _ = c.execute_sql("ROLLBACK;");
                            None
                        }
                        Err(other) => panic!("Unexpected commit error: {:?}", other),
                    },
                    Err(e) if matches!(e.sqlstate(), "40001" | "23505") => {
                        let _ = c.execute_sql("ROLLBACK;");
                        None
                    }
                    Err(other) => panic!("Unexpected insert error in explicit txn race: {:?}", other),
                }
            }));
        }
        let mut winning_tid = None;
        for j in joins {
            if let Some(t) = j.join().unwrap() {
                assert!(winning_tid.is_none(), "Two explicit txns succeeded for PK {}", round);
                winning_tid = Some(t);
            }
        }
        assert_eq!(winners.load(Ordering::Acquire), 1, "Expected exactly 1 explicit txn winner for PK {}", round);
        let stored = db
            .execute_sql(&format!("SELECT winner FROM race_t WHERE id = {};", round))
            .unwrap()
            .rows;
        assert_eq!(stored, vec![vec![Value::Int64(winning_tid.unwrap())]]);
    }

    assert_integrity_ok(&db);
    drop(db);
    cleanup(&p);
}
