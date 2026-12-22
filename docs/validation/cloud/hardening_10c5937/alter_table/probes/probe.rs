// ddl0/ddl1: committed splits, then CREATE TABLE without/with an open transaction, then a crash image.  vac: VACUUM with a concurrent autocommit writer.
use dovetail_common::Value; use dovetail_db::{Connection, Database, DatabaseOptions}; use std::{fs, sync::{atomic::{AtomicBool, Ordering::*}, Arc}, thread};
fn opts() -> DatabaseOptions { DatabaseOptions { buffer_pool_pages: 4096, sync_mode: dovetail_wal::SyncMode::Normal, wal_checkpoint_threshold_bytes: 0, ..Default::default() } }
fn check(q: &str, want: usize) -> (bool, String) { match Database::open(q, opts()) { Err(e) => (true, format!("OPEN FAILED: {e:?}")), Ok(db) => { let ic = db.verify_integrity(false);
  match db.execute_sql("SELECT id FROM t;") { Err(e) => (true, format!("SELECT FAILED: {e:?}")), Ok(r) => (ic != ["ok"] || r.rows.len() != want, format!("rows={}/{want} {:?}", r.rows.len(), &ic[..1])) } } } }
fn main() { let a: Vec<String> = std::env::args().collect(); let (d, mode, n) = (&a[1], a[2].as_str(), a[3].parse::<i64>().unwrap()); let pad = "x".repeat(300); let mut bad = 0;
  for it in 0..n { let _ = fs::remove_dir_all(d); fs::create_dir_all(d).unwrap(); let (p, q) = (format!("{d}/a.dtdb"), format!("{d}/b.dtdb")); let db = Arc::new(Database::open(&p, opts()).unwrap());
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, s TEXT);").unwrap(); let ins = |i: i64| db.execute_sql(&format!("INSERT INTO t VALUES ({i}, 0, '{pad}');")).unwrap();
    for i in 0..200 { ins(i * 1000); } db.checkpoint().unwrap();
    let (b, msg) = if mode == "vac" { let stop = Arc::new(AtomicBool::new(false)); let h = { let (db, stop, pad) = (db.clone(), stop.clone(), pad.clone()); thread::spawn(move || { let (mut ok, mut er, mut i) = (vec![], None, 0i64);
          while !stop.load(Relaxed) && er.is_none() { i += 1; let id = i * 1000 + 7; match db.execute_sql(&format!("INSERT INTO t VALUES ({id}, 0, '{pad}');")) { Ok(_) => ok.push(id), Err(e) => er = Some(format!("{e:?}")) } } (ok, er) }) };
        thread::sleep(std::time::Duration::from_millis(5)); let v = db.vacuum().map(|_| ()).map_err(|e| format!("{e:?}")); stop.store(true, Relaxed); let (ok, er) = h.join().unwrap();
        let ids: std::collections::HashSet<i64> = db.execute_sql("SELECT id FROM t;").unwrap().rows.iter().map(|r| match r[0] { Value::Int64(v) => v, _ => -1 }).collect();
        let lost = ok.iter().filter(|i| !ids.contains(i)).count(); let ic = db.verify_integrity(false); (lost > 0 || ic != ["ok"] || er.is_some() || v.is_err(), format!("acked={} lost={lost} vacuum={v:?} writer_err={er:?} {:?}", ok.len(), &ic[..1])) }
      else { for i in 0..200 { ins(i * 1000 + 1 + it); } let mut c = Connection::new(db.clone()); if mode == "ddl1" { c.begin().unwrap(); c.execute_sql(&format!("UPDATE t SET v = 9 WHERE id = {};", it % 200 * 1000)).unwrap(); }
        db.execute_sql("CREATE TABLE other (id BIGINT PRIMARY KEY);").unwrap(); fs::copy(&p, &q).unwrap(); fs::copy(format!("{p}.dtwal"), format!("{q}.dtwal")).unwrap(); let r = check(&q, 400); if mode == "ddl1" { let _ = c.rollback(); } r };
    if b { bad += 1; if bad <= 3 { println!("  it={it} {msg}"); } } } println!("mode={mode} runs={n} bad={bad}"); let _ = fs::remove_dir_all(d); }
