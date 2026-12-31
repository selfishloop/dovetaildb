//! Queries whose rows do not fit in `work_mem` give the same answers as those that have enough memory.

use std::sync::Arc;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

struct Fixture {
    c: Connection,
    path: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for end in ["", ".dtwal", ".dtdwb", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{end}", self.path.display()));
        }
    }
}

const ROWS: i64 = 60_000;

fn fixture(name: &str) -> Fixture {
    let path = std::env::temp_dir().join(format!("dovetail_large_{name}_{}.dtdb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
    let mut c = Connection::new(db);
    c.execute_sql_batch(
        "CREATE TABLE a(id INTEGER PRIMARY KEY, k bigint, few bigint, t text, n numeric, f float8, d timestamp);
         CREATE TABLE b(id INTEGER PRIMARY KEY, k bigint, few bigint, t text)",
    )
    .unwrap();
    // Keys that occur several times, that are missing on one side, and NULLs; one key has very many rows.
    c.execute_sql(&format!(
        "INSERT INTO a SELECT g, CASE WHEN g % 11 = 0 THEN NULL WHEN g % 13 = 0 THEN 7 ELSE g::bigint * 7919 % 40009 END, g % 9,
            CASE WHEN g % 17 = 0 THEN NULL ELSE 'text ' || (g::bigint * 31 % 30011) || repeat('x', g % 40) END,
            (g::bigint * 77 % 5003)::numeric / 100, (g % 101) / 7.0, timestamp '2026-01-01' + g * interval '1 minute'
         FROM generate_series(1, {ROWS}) g"
    ))
    .unwrap();
    c.execute_sql(
        "INSERT INTO b SELECT g, CASE WHEN g % 19 = 0 THEN NULL ELSE g::bigint * 104729 % 50021 END, g % 8, 'other ' || g FROM generate_series(1, 50000) g",
    )
    .unwrap();
    Fixture { c, path }
}

fn rows(c: &mut Connection, memory: &str, sql: &str) -> Vec<Vec<Value>> {
    c.execute_sql(&format!("SET work_mem = '{memory}'")).unwrap();
    c.execute_sql(sql).unwrap_or_else(|e| panic!("{e}: {sql}")).rows
}

/// With `ordered`, the order must be the same too.
fn check(c: &mut Connection, ordered: bool, sql: &str) {
    let mut expected = rows(c, "2GB", sql);
    assert!(!expected.is_empty(), "{sql}");
    for memory in ["64kB", "700kB"] {
        let mut found = rows(c, memory, sql);
        assert_eq!(found.len(), expected.len(), "{memory}: {sql}");
        if !ordered {
            for rows in [&mut expected, &mut found] {
                rows.sort_by_cached_key(|r| format!("{r:?}"));
            }
        }
        let differs = expected.iter().zip(&found).position(|(a, b)| a != b);
        assert!(differs.is_none(), "{memory}: {sql}\n{:?}\n{:?}", expected[differs.unwrap()], found[differs.unwrap()]);
    }
}

#[test]
fn sorting() {
    let mut f = fixture("sort");
    for order in ["t, id", "t DESC NULLS LAST, id", "few, n DESC, id", "f, d DESC", "lower(t) DESC, id % 7, id", "k NULLS FIRST, id"] {
        check(&mut f.c, true, &format!("SELECT * FROM a ORDER BY {order}"));
        check(&mut f.c, true, &format!("SELECT id, t FROM a ORDER BY {order} LIMIT 9000 OFFSET 500"));
        check(&mut f.c, true, &format!("SELECT id FROM a ORDER BY {order} LIMIT 10"));
    }
    // Equal rows stay in the order in which they came.
    check(&mut f.c, true, "SELECT few, id FROM a ORDER BY few");
    check(&mut f.c, true, "SELECT few, id FROM (SELECT * FROM a ORDER BY id DESC) s ORDER BY few DESC");
}

#[test]
fn joins() {
    let mut f = fixture("join");
    for kind in ["", "LEFT", "RIGHT", "FULL"] {
        check(&mut f.c, false, &format!("SELECT a.id, a.t, b.id, b.t FROM a {kind} JOIN b ON a.k = b.k"));
        check(&mut f.c, false, &format!("SELECT a.id, b.id FROM a {kind} JOIN b ON a.k = b.k AND a.few = b.few AND a.id > b.id"));
        check(&mut f.c, false, &format!("SELECT count(*), sum(a.id), sum(b.id) FROM b {kind} JOIN a ON a.k + 1 = b.k"));
    }
    check(&mut f.c, false, "SELECT a.id, b.id, c.id FROM a JOIN b ON a.k = b.k LEFT JOIN b c ON c.k = a.id AND c.few < 4");
    check(&mut f.c, false, "SELECT a.id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k AND b.few <> a.few)");
    check(&mut f.c, false, "SELECT a.id FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.k = a.k)");
    check(&mut f.c, false, "SELECT a.few, x.s FROM a JOIN (SELECT k, sum(id) s FROM b GROUP BY k) x ON x.k = a.k");
    // One key has more rows than fit in memory.
    check(&mut f.c, false, "SELECT count(*), sum(x.id), sum(y.id) FROM a x JOIN a y ON x.k = y.k AND x.id < 2000");
    // The first rows come without reading everything.
    assert_eq!(rows(&mut f.c, "64kB", "SELECT a.id FROM a JOIN b ON a.k = b.k LIMIT 10").len(), 10);
}

#[test]
fn groups() {
    let mut f = fixture("group");
    check(&mut f.c, false, "SELECT k, count(*), sum(id), min(t), max(n), avg(few) FROM a GROUP BY k");
    check(&mut f.c, false, "SELECT t, few, count(*) FILTER (WHERE id % 2 = 0), bool_or(id > 100) FROM a GROUP BY t, few HAVING count(*) > 0");
    check(&mut f.c, false, "SELECT k, count(DISTINCT few), string_agg(t, ',' ORDER BY id DESC) FROM a GROUP BY k");
    check(&mut f.c, false, "SELECT k, array_agg(id) FROM (SELECT * FROM a ORDER BY id DESC) s GROUP BY k");
    check(&mut f.c, false, "SELECT k, few, sum(id), grouping(k, few) FROM a GROUP BY GROUPING SETS ((k), (few), (k, few), ())");
    check(&mut f.c, false, "SELECT id, count(*) FROM a GROUP BY id");
    // Only some of the threads have more groups than fit.
    check(&mut f.c, false, "SELECT CASE WHEN id < 45000 OR id % 2 = 0 THEN id % 3 ELSE id END, count(*), sum(few) FROM a GROUP BY 1");
    check(&mut f.c, false, "SELECT DISTINCT t, few FROM a");
    check(&mut f.c, false, "SELECT k FROM a UNION SELECT k FROM b");
}

#[test]
fn groups_have_the_keys_of_their_rows() {
    let mut f = fixture("group_keys");
    // The values of some types can be read from the key of a group, others must be kept beside it. The first NULL
    // of a column comes before a value that must be kept.
    let sql = "ALTER TABLE a ADD COLUMN u uuid, ADD COLUMN b boolean, ADD COLUMN day date, ADD COLUMN hour time, ADD COLUMN late numeric;
        UPDATE a SET u = ('00000000-0000-0000-0000-' || lpad((id % 20011)::text, 12, '0'))::uuid, b = id % 3 = 0,
            day = date '2026-01-01' + id % 900, hour = time '00:00' + id % 1400 * interval '1 minute',
            late = CASE WHEN id > 50 THEN (id % 30011)::numeric / 4 END";
    f.c.execute_sql_batch(sql).unwrap();
    let columns = ["k", "few", "t", "n", "f", "d", "u", "b", "day", "hour", "late"];
    let all = rows(&mut f.c, "2GB", &format!("SELECT {}, id FROM a ORDER BY id", columns.join(", ")));
    for keys in [&[0][..], &[1], &[2], &[3], &[4], &[5], &[6], &[7], &[8], &[9], &[10], &[0, 7], &[2, 10], &[10, 8], &[1, 7, 9]] {
        let mut groups = std::collections::HashMap::<String, (i64, i64, std::collections::HashSet<String>)>::new();
        for row in &all {
            let Value::Int64(id) = row[columns.len()] else { panic!() };
            let key: Vec<&Value> = keys.iter().map(|k| &row[*k]).collect();
            let group = groups.entry(format!("{key:?}")).or_default();
            (group.0, group.1) = (group.0 + 1, group.1 + id);
            if row[1] != Value::Null && row[3] != Value::Null {
                group.2.insert(format!("{:?}", row[3]));
            }
        }
        let names: Vec<&str> = keys.iter().map(|k| columns[*k]).collect();
        let names = names.join(", ");
        for memory in ["64kB", "700kB", "2GB"] {
            let found = rows(&mut f.c, memory, &format!("SELECT {names}, count(*), sum(id)::bigint, count(DISTINCT n) FROM a GROUP BY {names}"));
            assert_eq!(found.len(), groups.len(), "{memory}: {names}");
            for row in found {
                let (key, results) = row.split_at(keys.len());
                let (count, sum, different) = &groups[&format!("{:?}", key.iter().collect::<Vec<_>>())];
                assert_eq!(results, [Value::Int64(*count), Value::Int64(*sum), Value::Int64(different.len() as i64)], "{memory}: {names}: {key:?}");
            }
        }
    }
    // Of equal values that look different, the first one is shown.
    let sql = "SELECT x::text, count(*) FROM (VALUES (NULL), (1.50), (1.5), (2), (1.500), (2.0), (NULL)) v(x) GROUP BY x ORDER BY x";
    let text = |s: &str| Value::Text(s.into());
    let expected = [vec![text("1.50"), Value::Int64(3)], vec![text("2"), Value::Int64(2)], vec![Value::Null, Value::Int64(2)]];
    assert_eq!(rows(&mut f.c, "2GB", sql), expected);
}

#[test]
fn different_values_are_counted() {
    let mut f = fixture("different");
    for memory in ["64kB", "2GB"] {
        for column in ["k", "t", "n", "f", "d", "few"] {
            let expected = rows(&mut f.c, "2GB", &format!("SELECT count(*) FROM (SELECT DISTINCT {column} FROM a WHERE {column} IS NOT NULL) s"));
            let sql = format!("SELECT count(DISTINCT {column}) FROM a");
            assert_eq!(rows(&mut f.c, memory, &sql), expected, "{memory}: {sql}");
        }
    }
    let sql = "SELECT few, count(DISTINCT x), count(DISTINCT x) FILTER (WHERE x > 1), sum(DISTINCT x), count(*) FROM
        (VALUES (1, 1.0), (1, 1.00), (1, NULL), (1, 2), (2, NULL), (2, NULL), (3, 5)) v(few, x) GROUP BY GROUPING SETS ((few), ()) ORDER BY few";
    let found = rows(&mut f.c, "2GB", sql);
    let numbers = |r: &Vec<Value>| [&r[0], &r[1], &r[2], &r[4]].map(|v| if let Value::Int64(n) = v { *n } else { -1 });
    assert_eq!(found.iter().map(numbers).collect::<Vec<_>>(), [[1, 2, 1, 4], [2, 0, 0, 2], [3, 1, 1, 1], [-1, 3, 2, 7]]);
    let sql = "SELECT count(DISTINCT c), count(DISTINCT c || 'x') FROM (SELECT x::char(5) c FROM (VALUES ('a'), ('a  '), ('b'), (NULL)) v(x)) s";
    assert_eq!(rows(&mut f.c, "2GB", sql), [[Value::Int64(2), Value::Int64(2)]]);
}

#[test]
fn windows() {
    let mut f = fixture("window");
    let over = [
        "ORDER BY t, id",
        "PARTITION BY few ORDER BY n, id",
        "PARTITION BY k ORDER BY id DESC",
        "PARTITION BY few ORDER BY f",
        "PARTITION BY few ORDER BY id ROWS UNBOUNDED PRECEDING",
        "PARTITION BY k",
    ];
    for over in over {
        let is_total = over.contains("id");
        if is_total {
            check(&mut f.c, false, &format!("SELECT id, row_number() OVER (w), lag(id, 2) OVER (w), first_value(id) OVER (w) FROM a WINDOW w AS ({over})"));
        }
        check(&mut f.c, false, &format!("SELECT id, rank() OVER (w), dense_rank() OVER (w) FROM a WINDOW w AS ({over})"));
        check(&mut f.c, false, &format!("SELECT id, sum(id) OVER (w), count(t) FILTER (WHERE id % 3 = 0) OVER (w) FROM a WINDOW w AS ({over})"));
    }
    check(&mut f.c, false, "SELECT id, sum(id) OVER (PARTITION BY k ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING), ntile(4) OVER (PARTITION BY few ORDER BY id) FROM a");
    check(&mut f.c, true, "SELECT id, row_number() OVER (ORDER BY t, id), rank() OVER (PARTITION BY few ORDER BY f), max(id) OVER (PARTITION BY few) FROM a ORDER BY id");
}

/// Rows with running functions are the same as with the general way, which a frame that ends later uses.
#[test]
fn running_functions() {
    let mut f = fixture("running");
    let sql = |frame: &str| format!("SELECT id, sum(id) OVER (PARTITION BY few ORDER BY f {frame}) s FROM a ORDER BY id");
    let running = rows(&mut f.c, "16MB", &sql(""));
    let general = rows(&mut f.c, "16MB", &sql("RANGE BETWEEN UNBOUNDED PRECEDING AND 0::float8 FOLLOWING"));
    assert_eq!(running, general);
    let by_rows = rows(&mut f.c, "16MB", &sql(", id ROWS UNBOUNDED PRECEDING"));
    let general = rows(&mut f.c, "16MB", &sql(", id ROWS BETWEEN UNBOUNDED PRECEDING AND 0 FOLLOWING"));
    assert_eq!(by_rows, general);
}

#[test]
fn cursors() {
    let mut f = fixture("cursor");
    let c = &mut f.c;
    let expected = rows(c, "16MB", "SELECT id, t, n FROM a ORDER BY t, id");
    let read = |c: &mut Connection| {
        let mut cursor = c.open_cursor("SELECT id, t, n FROM a ORDER BY t, id", &[]).unwrap();
        let mut found = vec![];
        while let Some(row) = cursor.next_row().unwrap() {
            found.push(row);
        }
        assert!(cursor.next_row().unwrap().is_none());
        found
    };
    assert_eq!(read(c), expected);
    c.execute_sql("BEGIN").unwrap();
    // A cursor shows what its own transaction has written before it, and nothing later.
    c.execute_sql("UPDATE a SET t = 'changed' WHERE id = 5").unwrap();
    let mut cursor = c.open_cursor("SELECT id, t FROM a", &[]).unwrap();
    c.execute_sql("DELETE FROM a").unwrap();
    let mut count = 0;
    while let Some(row) = cursor.next_row().unwrap() {
        count += 1;
        assert!(row[0] != Value::Int64(5) || row[1] == Value::Text("changed".into()));
    }
    assert_eq!(count, ROWS);
    c.execute_sql("ROLLBACK").unwrap();

    c.execute_sql("BEGIN").unwrap();
    c.execute_sql("DECLARE k SCROLL CURSOR FOR SELECT id, t, n FROM a ORDER BY t, id").unwrap();
    let at = |from: usize, to: usize| expected[from..to].to_vec();
    let mut fetch = |what: &str| c.execute_sql(&format!("FETCH {what} FROM k")).unwrap().rows;
    let last = expected.len();
    assert_eq!(fetch("3"), at(0, 3));
    assert_eq!(fetch("ABSOLUTE 50000"), at(49_999, 50_000));
    assert_eq!(fetch("FORWARD 700"), at(50_000, 50_700));
    let mut backward = at(50_000, 50_699);
    backward.reverse();
    assert_eq!(fetch("BACKWARD 699"), backward);
    assert_eq!(fetch("RELATIVE 0"), at(50_000, 50_001));
    assert_eq!(fetch("LAST"), at(last - 1, last));
    assert_eq!(fetch("NEXT"), at(0, 0));
    assert_eq!(fetch("PRIOR"), at(last - 1, last));
    let mut all = at(0, last - 1);
    all.reverse();
    assert_eq!(fetch("BACKWARD ALL"), all);
    assert_eq!(fetch("ALL"), expected);
    c.execute_sql("COMMIT").unwrap();
}

#[test]
fn the_setting() {
    let mut f = fixture("setting");
    let mut show = |value: &str| {
        f.c.execute_sql(&format!("SET work_mem = {value}")).map(|_| f.c.execute_sql("SHOW work_mem").unwrap().rows[0][0].clone())
    };
    for (value, shown) in [("'64kB'", "64kB"), ("4096", "4MB"), ("'2048MB'", "2GB"), ("'1000kB'", "1000kB"), ("DEFAULT", "16MB")] {
        assert_eq!(show(value).unwrap(), Value::Text(shown.into()));
    }
    for value in ["'much'", "'63kB'", "'9999999GB'", "'-1'"] {
        assert_eq!(show(value).unwrap_err().sqlstate(), "22023", "{value}");
    }
}

/// Rows are kept as bytes before they are given out, in groups that grow, and columns are taken out of them.
#[test]
fn rows_of_all_sizes_come_out_whole() {
    let path = std::env::temp_dir().join(format!("dovetail_row_sizes_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let db = std::sync::Arc::new(dovetail_db::Database::open(path.join("db"), Default::default()).unwrap());
    let mut c = dovetail_db::Connection::new(db.clone());
    c.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, a TEXT, n INT, b TEXT, d NUMERIC)").unwrap();
    // Every value can be told from the key: some are NULL, some empty and some larger than a page.
    let (a, b) = ("CASE i % 5 WHEN 0 THEN NULL WHEN 1 THEN '' ELSE 'a' || i END", "CASE WHEN i % 97 = 0 THEN repeat(md5(i::text), 1500) WHEN i % 3 = 0 THEN NULL ELSE 'b' || i END");
    c.execute_sql(&format!("INSERT INTO t SELECT i, {a}, CASE WHEN i % 7 > 0 THEN i END, {b}, i / 8.0 FROM generate_series(1, 6000) i")).unwrap();
    c.execute_sql("CREATE INDEX t_n ON t (n)").unwrap();
    let mut other = dovetail_db::Connection::new(db.clone());
    other.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    other.execute_sql("SELECT count(*) FROM t").unwrap();
    // The other one must see the older versions between the others.
    c.execute_sql("UPDATE t SET a = 'new', b = 'new' WHERE id % 11 = 0").unwrap();
    c.execute_sql("DELETE FROM t WHERE id % 13 = 0").unwrap();
    let right = |from: &str| format!("SELECT i, {a}, CASE WHEN i % 7 > 0 THEN i END, {b}, i / 8.0 FROM generate_series(1, 6000) i {from}");
    for (columns, order) in [("id, a, n, b, d", ""), ("d, b, a, id, n", ""), ("id, a, n, b, d", " DESC")] {
        for (limit, rows) in [("", 6000), (" LIMIT 1", 1), (" LIMIT 16", 16), (" LIMIT 17", 17), (" LIMIT 700", 700)] {
            let of = |list: &str| list.replace("id", "i");
            let from = format!("ORDER BY i{order}{limit}");
            let expected = other.execute_sql(&format!("SELECT {} FROM ({}) s(i, a, n, b, d) ORDER BY i{order}", of(columns), right(&from))).unwrap().rows;
            let sql = format!("SELECT {columns} FROM t ORDER BY id{order}{limit}");
            assert_eq!(expected.len(), rows);
            assert!(other.execute_sql(&sql).unwrap().rows == expected, "{sql}");
            let query = other.prepare(&sql).unwrap();
            let mut cursor = other.open_prepared_cursor(&query, &[]).unwrap();
            for row in &expected {
                assert!(cursor.next_row().unwrap().as_ref() == Some(row), "cursor: {sql}");
            }
            assert!(cursor.next_row().unwrap().is_none());
        }
    }
    // The same column twice, and rows that an index finds.
    let twice = other.execute_sql("SELECT a, id, a FROM t WHERE n BETWEEN 100 AND 900 ORDER BY id").unwrap().rows;
    let expected = other.execute_sql(&format!("SELECT a, i, a FROM ({}) s(i, a, n, b, d) WHERE n BETWEEN 100 AND 900 ORDER BY i", right(""))).unwrap().rows;
    assert!(twice.len() > 600 && twice == expected);
    drop((c, other, db));
    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn a_time_limit_also_ends_queries_read_through_a_cursor() {
    let mut f = fixture("time_limit");
    let c = &mut f.c;
    let is_late = |e: dovetail_common::DovetailError| e.sqlstate() == "57014" && e.to_string().contains("statement timeout");
    let many = "generate_series(1, 2000000000) g";
    c.execute_sql("SET statement_timeout = '150ms'").unwrap();
    for transaction in [false, true] {
        if transaction {
            c.execute_sql("BEGIN").unwrap();
        }
        // Before the first row
        let query = c.prepare(&format!("SELECT count(*) FROM {many}")).unwrap();
        assert!(c.open_prepared_cursor(&query, &[]).err().is_some_and(is_late));
        if transaction {
            c.execute_sql("ROLLBACK").unwrap();
        }
    }
    // Between rows: the last ones of these wait for the end.
    let query = c.prepare(&format!("SELECT g FROM {many} WHERE g <= 5000")).unwrap();
    let mut cursor = c.open_prepared_cursor(&query, &[]).unwrap();
    assert!(cursor.is_streaming());
    let mut count = 0;
    let end = loop {
        match cursor.next_row() {
            Ok(Some(_)) => count += 1,
            end => break end,
        }
    };
    assert!(end.is_err_and(is_late) && (4000..5000).contains(&count));
    // The time that the program takes does not count.
    let query = c.prepare("SELECT id FROM a").unwrap();
    let mut cursor = c.open_prepared_cursor(&query, &[]).unwrap();
    assert!(cursor.is_streaming() && cursor.next_row().unwrap().is_some());
    std::thread::sleep(std::time::Duration::from_millis(400));
    let mut count = 1;
    while cursor.next_row().unwrap().is_some() {
        count += 1;
    }
    assert_eq!(count, ROWS);
}
