use dovetail_common::Value;
use dovetail_db::*;
use std::{sync::Arc, time::Instant};
fn main() {
    let dir = std::env::temp_dir().join(format!("uqb_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir); std::fs::create_dir_all(&dir).unwrap();
    let mut out = vec![];
    for (name, cols) in [("none", "v BIGINT, n BIGINT"), ("unique", "v BIGINT UNIQUE, n BIGINT")] {
        let db = Arc::new(Database::open(dir.join(name), DatabaseOptions::default()).unwrap());
        db.execute_sql(&format!("CREATE TABLE t (id BIGINT PRIMARY KEY, {cols})")).unwrap();
        if name == "none" { db.execute_sql("CREATE INDEX i ON t (v)").unwrap(); }
        let mut c = Connection::new(db.clone());
        const N: i64 = 60000;
        let ins = c.prepare("INSERT INTO t VALUES (?, ?, ?)").unwrap();
        let t = Instant::now();
        c.begin().unwrap();
        for i in 0..N { c.execute_prepared(&ins, &[Value::Int64(i), Value::Int64(i * 7919 % 1000003), Value::Int64(0)]).unwrap(); }
        c.commit().unwrap();
        out.push((format!("{name} insert"), N as f64 / t.elapsed().as_secs_f64()));
        for (what, sql) in [("update other col", "UPDATE t SET n = ? WHERE id = ?"), ("update key", "UPDATE t SET v = 2000000 + ? WHERE id = ?")] {
            let up = c.prepare(sql).unwrap();
            let t = Instant::now();
            c.begin().unwrap();
            for i in 0..N { c.execute_prepared(&up, &[Value::Int64(i), Value::Int64(i)]).unwrap(); }
            c.commit().unwrap();
            out.push((format!("{name} {what}"), N as f64 / t.elapsed().as_secs_f64()));
        }
        let t = Instant::now();
        for b in 0..60 { let v: Vec<String> = (0..1000).map(|i| { let k = N + b * 1000 + i; format!("({k}, {}, 0)", 5_000_000 + k) }).collect();
            db.execute_sql(&format!("INSERT INTO t VALUES {}", v.join(","))).unwrap(); }
        out.push((format!("{name} batch insert"), 60000.0 / t.elapsed().as_secs_f64()));
        let t = Instant::now();
        c.execute_sql("DELETE FROM t WHERE id < 60000").unwrap();
        out.push((format!("{name} delete"), N as f64 / t.elapsed().as_secs_f64()));
    }
    for (n, v) in out { println!("{n}|{v:.0}"); }
    let _ = std::fs::remove_dir_all(&dir);
}
