//! A subquery that runs for many rows uses an index at first and a hash table later. Nobody may notice
//! from the answers.

use dovetail_db::{Database, DatabaseOptions};

#[test]
fn an_index_and_a_hash_table_find_the_same_rows() {
    let dir = std::env::temp_dir().join(format!("dovetail_lookups_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::open(dir.join("db"), DatabaseOptions::default()).unwrap();
    let rows = |sql: &str| db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows;
    rows("CREATE TABLE a (id BIGINT PRIMARY KEY, k BIGINT, t TEXT)");
    rows("CREATE TABLE b (id BIGINT PRIMARY KEY, k BIGINT, v BIGINT, t TEXT)");
    rows("INSERT INTO a SELECT i, nullif(i % 2500, 7), 'k' || i % 90 FROM generate_series(1, 4000) i");
    // Rows of b that belong to no row of a have 0 in v.
    rows("INSERT INTO b SELECT i, i % 5000, CASE WHEN i % 5000 < 2500 THEN i % 13 + 1 ELSE 0 END, 'k' || i % 100 FROM generate_series(1, 30000) i");
    rows("CREATE INDEX b_k ON b (k); CREATE INDEX b_t ON b (t); ANALYZE");
    // Without an index on the expression there is only the hash table.
    for (sql, column) in [
        ("SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE {} = a.k AND v > 9) ORDER BY id", "k"),
        ("SELECT id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE {} = a.k AND v > a.id % 14) ORDER BY id", "k"),
        ("SELECT id, (SELECT sum(v) FROM b WHERE {} = a.k AND b.id > a.id) FROM a ORDER BY id", "k"),
        ("SELECT id, ARRAY(SELECT b.id FROM b WHERE {} = a.k ORDER BY b.id) FROM a ORDER BY id", "k"),
        ("SELECT id, (SELECT count(*) FROM b WHERE {} = a.t AND b.k = a.k + a.id - a.id) FROM a ORDER BY id", "t"),
        ("SELECT a.id, q.id FROM a, LATERAL (SELECT id FROM b WHERE {} = a.k ORDER BY id DESC LIMIT 2) q ORDER BY 1, 2", "k"),
        ("SELECT id FROM a WHERE id % 13 + 1 IN (SELECT b.v FROM b WHERE {} = a.k) ORDER BY id", "k"),
    ] {
        let with_index = rows(&sql.replace("{}", column));
        let expression = if column == "k" { "b.k + 0" } else { "b.t || ''" };
        assert!(with_index == rows(&sql.replace("{}", expression)), "{sql}");
        assert!(!with_index.is_empty(), "{sql}");
    }
    // The hash table would divide by zero, but not a row that is looked for.
    let found = rows("SELECT count(*) FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k AND 100 / b.v > 0)");
    assert_eq!(found, rows("SELECT count(*) FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k)"));
    // Rows that are written meanwhile are not seen by the same statement.
    rows("UPDATE b SET v = (SELECT count(*) FROM b x WHERE x.k = b.k)");
    assert_eq!(rows("SELECT DISTINCT v FROM b"), rows("SELECT 6::bigint"));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
