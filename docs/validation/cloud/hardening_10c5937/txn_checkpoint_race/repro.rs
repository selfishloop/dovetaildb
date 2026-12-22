// ckpt: writers update even rows in explicit transactions and ALWAYS roll back; the main thread commits odd rows, checkpoints
//       and copies the files as a crash image. In the recovered image even rows must be 0 and odd rows must hold the last commit.
// ddl:  committed inserts split leaves, an open transaction touches one row, CREATE TABLE flushes, then crash.
use dovetail_common::Value; use dovetail_db::{Connection, Database, DatabaseOptions};
use std::{fs, sync::{atomic::{AtomicBool, AtomicU64, Ordering::*}, Arc}, thread, time::{Duration, Instant}};
fn opts() -> DatabaseOptions { DatabaseOptions { buffer_pool_pages: 4096, sync_mode: dovetail_wal::SyncMode::Normal, wal_checkpoint_threshold_bytes: 0, ..Default::default() } }
fn image(p: &str, q: &str) -> Database { for s in [".dtwal", ".dtdwb", ".dtspill", ""] { let _ = fs::remove_file(format!("{q}{s}")); }
  fs::copy(p, q).unwrap(); fs::copy(format!("{p}.dtwal"), format!("{q}.dtwal")).unwrap(); Database::open(q, opts()).unwrap() }
fn ints(db: &Database, sql: &str) -> Vec<(i64, i64)> { db.execute_sql(sql).unwrap().rows.iter().map(|r| match (&r[0], &r[1]) { (Value::Int64(a), Value::Int64(b)) => (*a, *b), _ => (-1, -1) }).collect() }
fn main() { let a: Vec<String> = std::env::args().collect(); let (d, mode, secs) = (&a[1], a[2].as_str(), a[3].parse::<u64>().unwrap());
  let _ = fs::remove_dir_all(d); fs::create_dir_all(d).unwrap(); let (p, q) = (format!("{d}/a.dtdb"), format!("{d}/b.dtdb")); let pad = "x".repeat(300);
  if mode == "ddl" { let (mut bad, n) = (0, 40); for it in 0..n { let _ = fs::remove_dir_all(d); fs::create_dir_all(d).unwrap(); let db = Arc::new(Database::open(&p, opts()).unwrap());
      db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, s TEXT);").unwrap();
      for i in 0..200i64 { db.execute_sql(&format!("INSERT INTO t VALUES ({}, 0, '{pad}');", i * 1000)).unwrap(); } db.checkpoint().unwrap();
      for i in 0..200i64 { db.execute_sql(&format!("INSERT INTO t VALUES ({}, 0, '{pad}');", i * 1000 + 1 + it)).unwrap(); }
      let mut c = Connection::new(db.clone()); c.begin().unwrap(); c.execute_sql(&format!("UPDATE t SET v = 9 WHERE id = {};", (it % 200) * 1000)).unwrap();
      db.execute_sql("CREATE TABLE other (id BIGINT PRIMARY KEY);").unwrap();
      let r = image(&p, &q); let ic = r.verify_integrity(false); let rows = ints(&r, "SELECT id, v FROM t;"); let leak = rows.iter().filter(|x| x.1 != 0).count();
      if ic != ["ok"] || rows.len() != 400 || leak > 0 { bad += 1; if bad <= 3 { println!("  it={it} rows={}/400 leak={leak} {:?}", rows.len(), &ic[..ic.len().min(2)]); } } c.rollback().unwrap(); }
    println!("mode=ddl images={n} bad={bad}"); let _ = fs::remove_dir_all(d); return; }
  let db = Arc::new(Database::open(&p, opts()).unwrap()); let mut m = Connection::new(db.clone());
  for t in ["t", "big"] { m.execute_sql(&format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, v BIGINT, s TEXT);")).unwrap(); m.begin().unwrap();
    for i in 0..4000i64 { m.execute_sql(&format!("INSERT INTO {t} VALUES ({i}, 0, '{pad}');")).unwrap(); } m.commit().unwrap(); } db.checkpoint().unwrap();
  let stop = Arc::new(AtomicBool::new(false)); let txs = Arc::new(AtomicU64::new(0));
  let hs: Vec<_> = (0..3u64).map(|w| { let (db, stop, txs) = (db.clone(), stop.clone(), txs.clone()); thread::spawn(move || { let mut c = Connection::new(db); let mut x = 99 + w;
    while !stop.load(Relaxed) { c.begin().unwrap(); for _ in 0..4 { x ^= x << 13; x ^= x >> 7; x ^= x << 17; let _ = c.execute_sql(&format!("UPDATE t SET v = 777 WHERE id = {};", x % 2000 * 2)); }
      let _ = c.rollback(); txs.fetch_add(1, Relaxed); thread::sleep(Duration::from_micros(500 + x % 2500)); } }) }).collect();
  let (mut imgs, mut done, mut bad, mut leak, mut lost, mut ibad, mut k) = (0, 0, 0, 0usize, 0usize, 0, 0i64); let t0 = Instant::now();
  while t0.elapsed() < Duration::from_secs(secs) { k += 1;
    let ids: Vec<String> = (0..2000i64).step_by(7).map(|i| (i * 2 + 1).to_string()).collect(); let _ = &ids;
    for i in (0..2000i64).step_by(40) { loop { if db.execute_sql(&format!("UPDATE t SET v = {k} WHERE id = {};", i * 2 + 1)).is_ok() { break } } }
    db.execute_sql(&format!("UPDATE big SET v = {k} WHERE id >= 0;")).unwrap();
    let before = db.wal_len(&p); db.checkpoint().unwrap(); if db.wal_len(&p) < before { done += 1 }
    let r = image(&p, &q); imgs += 1; let ic = r.verify_integrity(false); let rows = ints(&r, "SELECT id, v FROM t;");
    let l = rows.iter().filter(|(i, v)| i % 2 == 0 && *v != 0).count(); let o = rows.iter().filter(|(i, v)| i % 80 == 1 && *v != k).count() + 4000usize.abs_diff(rows.len());
    leak += l; lost += o; if ic != ["ok"] { ibad += 1 } if l + o > 0 || ic != ["ok"] { bad += 1; if bad <= 3 { println!("  img={imgs} leaked={l} lost={o} {:?}", &ic[..ic.len().min(1)]); } } }
  stop.store(true, Relaxed); for h in hs { h.join().unwrap(); }
  println!("mode=ckpt images={imgs} checkpoints_done={done} bad={bad} leaked_uncommitted={leak} lost_committed={lost} integrity_bad={ibad} rolled_back_txns={}", txs.load(Relaxed)); drop(m); drop(db); let _ = fs::remove_dir_all(d); }
trait L { fn wal_len(&self, p: &str) -> u64; } impl L for Database { fn wal_len(&self, p: &str) -> u64 { fs::metadata(format!("{p}.dtwal")).map(|m| m.len()).unwrap_or(0) } }
