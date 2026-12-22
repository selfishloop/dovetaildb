// Index created while a row is changed by an open transaction; compare index lookups with the table afterwards.
use dovetail_common::Value; use dovetail_db::{Connection, Database, DatabaseOptions}; use std::sync::Arc;
fn main() { let d = std::env::args().nth(1).unwrap(); for own in [false, true] { for commit in [true, false] { for (kind, ddl, q) in [("btree", "CREATE INDEX ix ON t (v)", "SELECT id FROM t WHERE v = {}"), ("fts", "CREATE INDEX ix ON t USING fts (s)", "SELECT id FROM t WHERE s @@ 'word{}'")] {
  let _ = std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap(); let db = Arc::new(Database::open(format!("{d}/a.dtdb"), DatabaseOptions::default()).unwrap());
  db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, s TEXT)").unwrap(); for i in 0..20 { db.execute_sql(&format!("INSERT INTO t VALUES ({i}, {i}, 'word{i}')")).unwrap(); }
  let mut c = Connection::new(db.clone()); c.begin().unwrap(); c.execute_sql("UPDATE t SET v = 77, s = 'word77' WHERE id = 3").unwrap();
  let r = if own { c.execute_sql(ddl) } else { db.execute_sql(ddl) }; if commit { c.commit().unwrap() } else { c.rollback().unwrap() }
  let k = if commit { 77 } else { 3 }; let found: Vec<i64> = db.execute_sql(&q.replace("{}", &k.to_string())).unwrap().rows.iter().map(|r| match r[0] { Value::Int64(v) => v, _ => -1 }).collect();
  println!("{kind} own_txn={own} commit={commit} ddl={} lookup={found:?} {} integrity={:?}", if r.is_ok() { "ok" } else { "refused" }, if found == [3] { "OK" } else { "WRONG" }, db.verify_integrity(false)); } } } let _ = std::fs::remove_dir_all(&d); }
