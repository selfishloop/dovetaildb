use dovetail_common::Value;
use dovetail_db::{Database, DatabaseOptions};

fn fresh_db(name: &str) -> (std::path::PathBuf, Database) {
    let p = std::env::temp_dir().join(format!(
        "dovetail_audit_{}_{}.dtdb",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(format!("{}.dtwal", p.display()));
    let _ = std::fs::remove_file(format!("{}.lock", p.display()));
    let _ = std::fs::remove_file(format!("{}.dtdwb", p.display()));
    let db = Database::open(&p, DatabaseOptions::default()).unwrap();
    (p, db)
}

fn cleanup_db(p: &std::path::Path) {
    let _ = std::fs::remove_file(p);
    let _ = std::fs::remove_file(format!("{}.dtwal", p.display()));
    let _ = std::fs::remove_file(format!("{}.lock", p.display()));
    let _ = std::fs::remove_file(format!("{}.dtdwb", p.display()));
}

#[test]
fn group_by_and_order_by_nulls_first_last_asc_desc_and_multi_col() {
    let (p, db) = fresh_db("order_nulls");

    db.execute_sql(
        r#"
        CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER, v INTEGER);
        INSERT INTO t VALUES
            (1, NULL, 10),
            (2, 2, 20),
            (3, 1, 30),
            (4, NULL, 40),
            (5, 1, 15),
            (6, 2, NULL);
        "#,
    )
    .unwrap();

    // 1. GROUP BY without NULLS clause (default as in PostgreSQL: ASC -> NULLS LAST, DESC -> NULLS FIRST)
    let r_def_asc = db
        .execute_sql("SELECT k, COUNT(*) AS cnt FROM t GROUP BY k ORDER BY k;")
        .unwrap();
    assert_eq!(
        r_def_asc.rows,
        vec![
            vec![Value::Int64(1), Value::Int64(2)],
            vec![Value::Int64(2), Value::Int64(2)],
            vec![Value::Null, Value::Int64(2)],
        ]
    );

    let r_def_desc = db
        .execute_sql("SELECT k, COUNT(*) AS cnt FROM t GROUP BY k ORDER BY k DESC;")
        .unwrap();
    assert_eq!(
        r_def_desc.rows,
        vec![
            vec![Value::Null, Value::Int64(2)],
            vec![Value::Int64(2), Value::Int64(2)],
            vec![Value::Int64(1), Value::Int64(2)],
        ]
    );

    // 2. GROUP BY + explicit NULLS FIRST / NULLS LAST with ASC and DESC
    let r_asc_nf = db
        .execute_sql("SELECT k, COUNT(*) AS cnt FROM t GROUP BY k ORDER BY k ASC NULLS FIRST;")
        .unwrap();
    assert_eq!(
        r_asc_nf.rows,
        vec![
            vec![Value::Null, Value::Int64(2)],
            vec![Value::Int64(1), Value::Int64(2)],
            vec![Value::Int64(2), Value::Int64(2)],
        ]
    );

    let r_asc_nl = db
        .execute_sql("SELECT k, COUNT(*) AS cnt FROM t GROUP BY k ORDER BY k ASC NULLS LAST;")
        .unwrap();
    assert_eq!(r_asc_nl.rows, r_def_asc.rows);

    // Bare `ORDER BY k NULLS FIRST` / `ORDER BY k NULLS LAST` (omitting ASC)
    let r_bare_nf = db
        .execute_sql("SELECT k, COUNT(*) AS cnt FROM t GROUP BY k ORDER BY k NULLS FIRST;")
        .unwrap();
    assert_eq!(r_bare_nf.rows, r_asc_nf.rows);

    let r_bare_nl = db
        .execute_sql("SELECT k, COUNT(*) AS cnt FROM t GROUP BY k ORDER BY k NULLS LAST;")
        .unwrap();
    assert_eq!(r_bare_nl.rows, r_asc_nl.rows);

    let r_desc_nf = db
        .execute_sql("SELECT k, COUNT(*) AS cnt FROM t GROUP BY k ORDER BY k DESC NULLS FIRST;")
        .unwrap();
    assert_eq!(r_desc_nf.rows, r_def_desc.rows);

    let r_desc_nl = db
        .execute_sql("SELECT k, COUNT(*) AS cnt FROM t GROUP BY k ORDER BY k DESC NULLS LAST;")
        .unwrap();
    assert_eq!(
        r_desc_nl.rows,
        vec![
            vec![Value::Int64(2), Value::Int64(2)],
            vec![Value::Int64(1), Value::Int64(2)],
            vec![Value::Null, Value::Int64(2)],
        ]
    );

    // 3. Multi-column ORDER BY with independent NULLS FIRST / NULLS LAST
    let r_multi = db
        .execute_sql("SELECT id, k, v FROM t ORDER BY k ASC NULLS LAST, v DESC NULLS FIRST;")
        .unwrap();
    let ids: Vec<i64> = r_multi
        .rows
        .iter()
        .map(|r| match r[0] {
            Value::Int64(n) => n,
            _ => panic!("expected int"),
        })
        .collect();
    // k=1: v=30 (id 3), v=15 (id 5)
    // k=2: v=NULL (id 6, NULLS FIRST!), v=20 (id 2)
    // k=NULL (NULLS LAST!): v=40 (id 4), v=10 (id 1)
    assert_eq!(ids, vec![3, 5, 6, 2, 4, 1]);

    // 4. Window function ORDER BY NULLS LAST
    let r_win = db
        .execute_sql(
            "SELECT id, ROW_NUMBER() OVER (ORDER BY k ASC NULLS LAST, id ASC) AS rn FROM t ORDER BY rn;",
        )
        .unwrap();
    let win_ids: Vec<i64> = r_win
        .rows
        .iter()
        .map(|r| match r[0] {
            Value::Int64(n) => n,
            _ => panic!("expected int"),
        })
        .collect();
    assert_eq!(win_ids, vec![3, 5, 2, 6, 1, 4]);

    drop(db);
    cleanup_db(&p);
}

#[test]
fn null_three_valued_logic_for_in_and_not_in() {
    let (p, db) = fresh_db("null_not_in");
    db.execute_sql(
        r#"
        CREATE TABLE t(id INTEGER PRIMARY KEY, k INTEGER);
        INSERT INTO t VALUES (1, 1), (2, 2), (3, NULL);
        CREATE TABLE s(id INTEGER PRIMARY KEY, k INTEGER);
        INSERT INTO s VALUES (1, 1), (2, NULL);
        "#,
    )
    .unwrap();

    // `k NOT IN (1, NULL)` -> UNKNOWN for every non-matching row -> 0 rows
    let r1 = db
        .execute_sql("SELECT id FROM t WHERE k NOT IN (1, NULL) ORDER BY id;")
        .unwrap();
    assert!(r1.rows.is_empty(), "expected 0 rows, got {:?}", r1.rows);

    // `k IN (1, NULL)` -> matches only k=1 (id=1); k=2 and k=NULL evaluate to UNKNOWN
    let r2 = db
        .execute_sql("SELECT id FROM t WHERE k IN (1, NULL) ORDER BY id;")
        .unwrap();
    assert_eq!(r2.rows, vec![vec![Value::Int64(1)]]);

    // Subquery `k NOT IN (SELECT k FROM s)` (contains NULL) -> 0 rows
    let r3 = db
        .execute_sql("SELECT id FROM t WHERE k NOT IN (SELECT k FROM s) ORDER BY id;")
        .unwrap();
    assert!(r3.rows.is_empty(), "expected 0 rows, got {:?}", r3.rows);

    // Without NULL in list: `k NOT IN (1, 99)` -> matches only k=2 (id=2); k=NULL is excluded
    let r4 = db
        .execute_sql("SELECT id FROM t WHERE k NOT IN (1, 99) ORDER BY id;")
        .unwrap();
    assert_eq!(r4.rows, vec![vec![Value::Int64(2)]]);

    drop(db);
    cleanup_db(&p);
}

#[test]
fn gin_nested_jsonb_excludes_split_array_elements_and_matches_full_scan() {
    let (p, db) = fresh_db("gin_nested_split");
    db.execute_sql(
        r#"
        CREATE TABLE docs (id INTEGER PRIMARY KEY, payload JSONB);
        INSERT INTO docs VALUES
            (1, '{"items":[{"a":1,"b":2}]}'),
            (2, '{"items":[{"a":1},{"b":2}]}'),
            (3, '{"items":[{"a":1,"b":2,"c":3},{"a":9}]}'),
            (4, '{"items":[{"a":2,"b":1}]}'),
            (5, '{"other":{"a":1,"b":2}}');
        "#,
    )
    .unwrap();

    let query = r#"SELECT id FROM docs WHERE payload @> '{"items":[{"a":1,"b":2}]}' ORDER BY id;"#;
    let no_idx = db.execute_sql(query).unwrap();
    assert_eq!(
        no_idx.rows,
        vec![vec![Value::Int64(1)], vec![Value::Int64(3)]],
        "doc 2 (split across two array elements) MUST be excluded"
    );

    db.execute_sql("CREATE INDEX idx_docs_gin ON docs USING GIN (payload);")
        .unwrap();

    let plan = db.execute_sql(&format!("EXPLAIN {}", query)).unwrap();
    let plan_txt: String = plan
        .rows
        .iter()
        .map(|r| format!("{:?}", r))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        plan_txt.contains("GIN"),
        "EXPLAIN did not show GIN index path:\n{}",
        plan_txt
    );

    let with_idx = db.execute_sql(query).unwrap();
    assert_eq!(
        with_idx.rows, no_idx.rows,
        "GIN-indexed result must match non-indexed result exactly"
    );

    drop(db);
    cleanup_db(&p);
}

#[test]
fn fts_equal_bm25_scores_have_deterministic_tie_break() {
    let (p, db) = fresh_db("fts_tiebreak");
    db.execute_sql(
        r#"
        CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
        INSERT INTO notes VALUES
            (30, 'rust wal engine'),
            (10, 'rust wal engine'),
            (20, 'rust wal engine'),
            (40, 'unrelated text');
        CREATE INDEX idx_notes_fts ON notes USING FTS (body);
        "#,
    )
    .unwrap();

    // 1. General path with explicit deterministic tie-break: score DESC, id ASC
    let r = db
        .execute_sql(
            "SELECT id, fts_rank(body, 'rust wal') AS sc FROM notes WHERE fts_match(body, 'rust wal') ORDER BY sc DESC, id ASC;",
        )
        .unwrap();
    let ids: Vec<i64> = r
        .rows
        .iter()
        .map(|row| match row[0] {
            Value::Int64(n) => n,
            _ => panic!("expected int"),
        })
        .collect();
    assert_eq!(ids, vec![10, 20, 30]);
    // Verify identical texts have identical BM25 scores
    assert_eq!(r.rows[0][1], r.rows[1][1]);
    assert_eq!(r.rows[1][1], r.rows[2][1]);

    // 2. Fast Path B (Top-K BM25 with LIMIT) uses deterministic `score DESC, pk ASC` tie-break
    let r_topk = db
        .execute_sql(
            "SELECT id FROM notes WHERE fts_match(body, 'rust wal') ORDER BY fts_rank(body, 'rust wal') DESC LIMIT 3;",
        )
        .unwrap();
    let topk_ids: Vec<i64> = r_topk
        .rows
        .iter()
        .map(|row| match row[0] {
            Value::Int64(n) => n,
            _ => panic!("expected int"),
        })
        .collect();
    assert_eq!(topk_ids, vec![10, 20, 30]);

    drop(db);
    cleanup_db(&p);
}
