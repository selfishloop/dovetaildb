//! Ranges and equality through an index give the same rows as without one, also where the bytes of a
//! key end with 0xFF, so that the next key has a carry.

use dovetail_common::Value;
use dovetail_db::{Database, DatabaseOptions};

#[test]
fn ranges_do_not_skip_or_add_rows() {
    let path = std::env::temp_dir().join(format!("dovetail_index_ranges_{}.dtdb", std::process::id()));
    for suffix in ["", ".dtwal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    let db = Database::open(&path, DatabaseOptions::default()).unwrap();
    db.execute_sql("CREATE TABLE plain (g INT, n BIGINT, d DOUBLE PRECISION, s TEXT)").unwrap();
    db.execute_sql("CREATE TABLE indexed (g INT, n BIGINT, d DOUBLE PRECISION, s TEXT, PRIMARY KEY (g, n))").unwrap();
    for column in ["n", "d", "s"] {
        db.execute_sql(&format!("CREATE INDEX ON indexed ({column})")).unwrap();
    }
    db.execute_sql("CREATE INDEX ON indexed (g, s)").unwrap();
    let limits: Vec<i64> = [0, 255, 256, 511, 65_535, 16_777_215, 4_294_967_295, 1 << 53]
        .into_iter()
        .flat_map(|n| [n, -n - 1])
        .collect();
    let mut numbers: Vec<i64> = limits.iter().flat_map(|n| n - 2..=n + 2).chain(250..600).collect();
    numbers.sort_unstable();
    numbers.dedup();
    for g in [1, 255, 256] {
        let rows: Vec<String> = numbers.iter().map(|n| format!("({g}, {n}, {n}, 'k{n}')")).collect();
        for table in ["plain", "indexed"] {
            db.execute_sql(&format!("INSERT INTO {table} VALUES {}", rows.join(", "))).unwrap();
        }
    }
    let count = |table: &str, condition: &str| {
        let rows = db.execute_sql(&format!("SELECT count(*), sum(n), min(n), max(n) FROM {table} WHERE {condition}")).unwrap().rows;
        rows.into_iter().next().unwrap()
    };
    for &limit in &limits {
        for op in ["=", "<", "<=", ">", ">="] {
            for condition in [
                format!("n {op} {limit}"),
                format!("d {op} {limit}"),
                format!("s {op} 'k{limit}'"),
                format!("g = 255 AND n {op} {limit}"),
                format!("g = 255 AND s {op} 'k{limit}'"),
                format!("g {op} 255 AND n = {limit}"),
                format!("n {op} {limit} AND n < {limit} + 100"),
            ] {
                assert_eq!(count("indexed", &condition), count("plain", &condition), "{condition}");
            }
        }
    }
    let rows = db.execute_sql("SELECT count(*) FROM indexed WHERE g = 1 AND n > 255 AND n <= 599").unwrap().rows;
    assert_eq!(rows, [[Value::Int64(344)]]);
    drop(db);
    for suffix in ["", ".dtwal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

/// The rows in a range of the primary key are not checked again. The same condition on `coalesce(id, 0)` reads all.
#[test]
fn ranges_of_the_key_are_exact() {
    use dovetail_db::Connection;
    let dir = std::env::temp_dir().join(format!("dovetail_key_ranges_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = std::sync::Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    let (mut c, mut other) = (Connection::new(db.clone()), Connection::new(db));
    c.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
    c.execute_sql("INSERT INTO t SELECT i, i % 10 FROM generate_series(-300, 300) i").unwrap();
    c.execute_sql("INSERT INTO t VALUES (-9223372036854775808, 1), (-9223372036854775807, 2), (9223372036854775806, 3), (9223372036854775807, 4)").unwrap();
    let limits = ["-9223372036854775808", "-9223372036854775807", "-1", "0", "7", "9223372036854775806", "9223372036854775807", "NULL::bigint"];
    // Another transaction has changed rows that this snapshot still sees as they were.
    c.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    c.execute_sql("SELECT count(*) FROM t").unwrap();
    other.execute_sql("DELETE FROM t WHERE id BETWEEN 3 AND 9").unwrap();
    other.execute_sql("UPDATE t SET v = 100 WHERE id BETWEEN -5 AND 1").unwrap();
    for round in 0..2 {
        let mut same = |condition: String| {
            let mut of = |id: &str| c.execute_sql(&format!("SELECT id, v FROM t WHERE {} ORDER BY id", condition.replace('#', id))).unwrap().rows;
            assert_eq!(of("id"), of("coalesce(id, 0)"), "round {round}: {condition}");
        };
        for a in limits {
            for op in ["<", "<=", ">", ">="] {
                same(format!("# {op} {a}"));
                same(format!("{a} {op} # AND v <> 3"));
                for b in limits {
                    for second in ["<", "<=", ">", ">=", "="] {
                        same(format!("# {op} {a} AND # {second} {b}"));
                    }
                }
            }
        }
        same("# BETWEEN -5 AND 12 AND # > -3 AND # < 11 AND v + 0 < 9".into());
        if round == 0 {
            c.execute_sql("COMMIT").unwrap();
        }
    }
    // Statements that read the table which they change, and rows that they no longer see.
    c.execute_sql("CREATE TABLE u AS SELECT * FROM t WHERE id BETWEEN -300 AND 300").unwrap();
    c.execute_sql("CREATE TABLE w (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
    c.execute_sql("INSERT INTO w SELECT * FROM u").unwrap();
    for sql in [
        "UPDATE $ SET v = (SELECT sum(x.v) FROM $ x WHERE x.id >= $.id - 2 AND x.id < $.id + 3)",
        "UPDATE $ SET v = v + (SELECT count(*) FROM $ x WHERE x.id > $.id) WHERE id > 100 AND id <= 150",
        "DELETE FROM $ WHERE id > 200 AND id < 250 AND v > (SELECT avg(x.v) FROM $ x WHERE x.id BETWEEN 190 AND 260)",
        "INSERT INTO $ SELECT id + 1000, (SELECT max(y.v) FROM $ y WHERE y.id < x.id) FROM $ x WHERE id > 250 AND id <= 300",
    ] {
        let changed = ["u", "w"].map(|t| c.execute_sql(&sql.replace('$', t)).unwrap().rows_affected);
        assert_eq!(changed[0], changed[1], "{sql}");
        let [a, b] = ["u", "w"].map(|t| c.execute_sql(&format!("SELECT id, v FROM {t} ORDER BY id")).unwrap().rows);
        assert_eq!(a, b, "{sql}");
    }
    // A query sees the table as it was before a statement of its WITH clause.
    for range in ["# > -4 AND # <= 4", "# >= -4 AND # < 4", "# < -297", "# > 1299", "# > NULL", "# <= NULL::bigint AND # > 0"] {
        let of = |t: &str, id: &str| {
            let range = range.replace('#', id);
            format!("WITH gone AS (DELETE FROM {t} WHERE id = 2 RETURNING id) SELECT id, v, (SELECT count(*) FROM gone) FROM {t} WHERE {range} ORDER BY id")
        };
        c.execute_sql("BEGIN").unwrap();
        let found = c.execute_sql(&of("w", "id")).unwrap().rows;
        c.execute_sql("ROLLBACK").unwrap();
        c.execute_sql("BEGIN").unwrap();
        let right = c.execute_sql(&of("w", "coalesce(id, 0)")).unwrap().rows;
        c.execute_sql("ROLLBACK").unwrap();
        assert_eq!(found, right, "{range}");
        assert_eq!(found.is_empty(), range.contains("NULL"), "{range}");
    }
    drop((c, other));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A scan pauses after some thousand rows, also when the range ends on the page where it is.
#[test]
fn ranges_of_every_length_are_complete() {
    let path = std::env::temp_dir().join(format!("dovetail_range_lengths_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let db = std::sync::Arc::new(dovetail_db::Database::open(path.join("db"), Default::default()).unwrap());
    let mut c = dovetail_db::Connection::new(db.clone());
    c.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, n INT)").unwrap();
    c.execute_sql("INSERT INTO t SELECT i, i FROM generate_series(1, 30000) i").unwrap();
    for order in ["", " ORDER BY id DESC"] {
        let query = c.prepare(&format!("SELECT id, n FROM t WHERE id >= $1 AND id < $2{order}")).unwrap();
        for from in [1, 2, 10_001] {
            for len in (1..40).chain((40..12_000).step_by(131)) {
                let rows = c.execute_prepared(&query, &[dovetail_common::Value::Int64(from), dovetail_common::Value::Int64(from + len)]).unwrap().rows;
                assert_eq!(rows.len() as i64, len, "from {from}{order}");
            }
        }
    }
    drop((c, db));
    let _ = std::fs::remove_dir_all(&path);
}
