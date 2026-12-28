//! A join tries an index before it reads a whole table into a hash table. Nobody may notice from the
//! answers how many rows there were.

use dovetail_db::{Database, DatabaseOptions};

fn open(name: &str) -> (Database, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("dovetail_few_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::open(dir.join("db"), DatabaseOptions::default()).unwrap();
    for sql in [
        "CREATE TABLE a (id BIGINT PRIMARY KEY, k BIGINT, g BIGINT, t TEXT)",
        "CREATE TABLE b (id BIGINT PRIMARY KEY, k BIGINT, v BIGINT, t TEXT)",
        "CREATE TABLE c (id BIGINT PRIMARY KEY, name TEXT)",
        // Some rows have no partner in b, some have NULL, some have several.
        "INSERT INTO a SELECT i, nullif(i * 7 % 23000, 21), i % 900, 'a' || i FROM generate_series(1, 60000) i",
        "INSERT INTO b SELECT i, i * 3 % 9001, i % 17, 'b' || i FROM generate_series(1, 20000) i",
        "CREATE TABLE d (id BIGINT PRIMARY KEY, v BIGINT)",
        "INSERT INTO d SELECT i, i % 5 FROM generate_series(1, 21000) i",
        "INSERT INTO c SELECT i, 'c' || i FROM generate_series(0, 899) i",
        // Partners of a row stand in another order here than in the table.
        "CREATE INDEX b_k ON b (k, v)",
    ] {
        db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    (db, dir)
}

#[test]
fn few_and_many_rows_have_the_same_partners() {
    let (db, dir) = open("same");
    let rows = |sql: &str| db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows;
    // {b} is a column of b, {l} a part of a. The limit of a join with b is near 650 rows.
    let queries = [
        "SELECT a.id, b.id, b.v FROM a JOIN b ON {id} = a.k WHERE {l} ORDER BY 1, 2",
        "SELECT a.id, b.id, b.t FROM a LEFT JOIN b ON {id} = a.k WHERE {l} ORDER BY 1, 2",
        "SELECT a.id, b.id, b.v FROM a LEFT JOIN b ON {id} = a.k AND b.v > a.id % 17 WHERE {l} ORDER BY 1, 2",
        "SELECT a.id, b.id FROM a JOIN b ON {k} = a.k WHERE {l} ORDER BY 1, 2",
        "SELECT a.id, b.id FROM a LEFT JOIN b ON {k} = a.k AND b.v < 9 WHERE {l} ORDER BY 1, 2",
        "SELECT count(*), count(b.id), sum(b.v) FROM a LEFT JOIN b ON {id} = a.k WHERE {l}",
        "SELECT a.id, c.name, b.id FROM a JOIN c ON c.id = a.g LEFT JOIN b ON {id} = a.k WHERE {l} ORDER BY 1, 3",
        "SELECT a.id, x.id, y.id FROM a LEFT JOIN b x ON x.k = a.k LEFT JOIN b y ON {y} = x.v + a.id WHERE {l} ORDER BY 1, 2, 3",
        "SELECT a.id, x.id, y.id FROM a LEFT JOIN b x ON x.id = a.k LEFT JOIN b y ON {y} = x.k WHERE {l} ORDER BY 1, 2, 3",
        "SELECT c.id, (SELECT sum(b.v) FROM a JOIN b ON {id} = a.k WHERE {l} AND a.g = c.id) FROM c WHERE c.id < 60 ORDER BY 1",
        "SELECT a.id, d.id, d.v FROM a JOIN d ON {d} = a.k WHERE {l} ORDER BY 1",
        "SELECT a.id, d.v, b.id FROM a JOIN d ON {d} = a.k JOIN b ON {k} = a.k ORDER BY 1, 3",
        "SELECT a.id, b.id FROM b RIGHT JOIN a ON {id} = a.k WHERE {l} ORDER BY 1, 2",
        "SELECT a.id, b.id FROM b FULL JOIN a ON {id} = a.k WHERE {l} ORDER BY 1, 2",
    ];
    for query in queries {
        for part in ["a.id = 77", "a.id BETWEEN 100 AND 130", "a.id > 59000", "a.id >= 1000 AND a.id < 4000", "a.id > 0", "a.g = 5", "a.id > 90000"] {
            let sql = query.replace("{l}", part);
            let with_index = rows(&sql.replace("{id}", "b.id").replace("{y}", "y.id").replace("{d}", "d.id").replace("{k}", "b.k"));
            let without = rows(&sql.replace("{id}", "(b.id + 0)").replace("{y}", "(y.id + 0)").replace("{d}", "(d.id + 0)").replace("{k}", "(b.k + 0)"));
            assert!(with_index == without, "{sql}: {} and {} rows", with_index.len(), without.len());
        }
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_order_of_the_first_table_stays() {
    let (db, dir) = open("order");
    let rows = |sql: &str| db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows;
    for (sql, count) in [
        ("SELECT a.id FROM a JOIN b ON b.id = a.k ORDER BY a.id", None),
        ("SELECT a.id FROM a LEFT JOIN b ON b.id = a.k ORDER BY a.id", Some(60_000)),
        ("SELECT a.id FROM a LEFT JOIN b ON b.id = a.k ORDER BY a.id LIMIT 20", Some(20)),
        ("SELECT a.id FROM a LEFT JOIN b ON b.id = a.k ORDER BY a.id LIMIT 5000 OFFSET 300", Some(5000)),
        ("SELECT a.id FROM a JOIN d ON d.id = a.k ORDER BY a.id LIMIT 20", Some(20)),
        ("SELECT a.id FROM a JOIN d ON d.id = a.k ORDER BY a.id LIMIT 9000 OFFSET 700", Some(9000)),
        ("SELECT b.id FROM b JOIN a ON b.id = a.k WHERE a.id BETWEEN 100 AND 5000 ORDER BY b.id", None),
        ("SELECT b.id FROM b JOIN a ON b.k = a.k WHERE a.id BETWEEN 100 AND 130 ORDER BY b.id", None),
    ] {
        let found = rows(sql);
        assert!(found.windows(2).all(|w| w[0][0].as_ref_i64() <= w[1][0].as_ref_i64()), "{sql}");
        assert!(!found.is_empty() && count.is_none_or(|count| found.len() == count), "{sql}: {}", found.len());
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_few_rows_do_not_read_the_other_table() {
    let (db, dir) = open("plan");
    let plan = |sql: &str| format!("{:?}", db.execute_sql(&format!("EXPLAIN {sql}")).unwrap().rows);
    // How many rows this range has is not known before.
    let sql = "SELECT a.id, b.v FROM a JOIN b ON b.id = a.k WHERE a.id >= 100 AND a.id < 100 + abs(-20)";
    let found = plan(sql);
    assert!(found.contains("rows instead") || found.contains("Nested Loop"), "{found}");
    let found = plan("SELECT a.id, b.v FROM a LEFT JOIN b ON b.id = a.k ORDER BY a.id LIMIT 20");
    assert!(found.contains("rows instead"), "{found}");
    let found = plan("SELECT a.id, d.v FROM a JOIN d ON d.id = a.k ORDER BY a.id LIMIT 20");
    assert!(found.contains("rows instead") && found.contains("Index Scan using d_pkey on d") && !found.contains("Sort"), "{found}");
    // A volatile side gives other rows the second time.
    let found = plan("SELECT q.id, b.v FROM (SELECT id, k FROM a WHERE random() < 0.5 OFFSET 0) q LEFT JOIN b ON b.id = q.k");
    assert!(!found.contains("rows instead"), "{found}");
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

trait Number {
    fn as_ref_i64(&self) -> i64;
}

impl Number for dovetail_common::Value {
    fn as_ref_i64(&self) -> i64 {
        match self {
            dovetail_common::Value::Int64(n) => *n,
            other => panic!("{other:?} is not a number"),
        }
    }
}
