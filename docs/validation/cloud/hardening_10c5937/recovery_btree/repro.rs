// 8 threads insert interleaved key ranges into a fresh table; large pool, no checkpoint, no kill.
use dovetail_common::Value; use dovetail_db::{Connection, Database, DatabaseOptions};
use std::{collections::HashSet, fs, sync::{Arc, Barrier}, thread};
fn main() { let a: Vec<String> = std::env::args().collect(); let (d, n, txn) = (&a[1], a[2].parse::<usize>().unwrap(), a[3] == "txn");
  let (mut live_bad, mut re_bad, mut lost, mut shown) = (0, 0, 0usize, 0);
  for it in 0..n { let _ = fs::remove_dir_all(d); fs::create_dir_all(d).unwrap(); let p = format!("{d}/a.dtdb");
    let opts = || DatabaseOptions { buffer_pool_pages: 2048, sync_mode: dovetail_wal::SyncMode::Normal, wal_checkpoint_threshold_bytes: 0, ..Default::default() };
    let db = Arc::new(Database::open(&p, opts()).unwrap());
    Connection::new(db.clone()).execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, s TEXT);").unwrap();
    let bar = Arc::new(Barrier::new(8));
    let hs: Vec<_> = (0..8i64).map(|w| { let (db, bar) = (db.clone(), bar.clone()); thread::spawn(move || { let mut c = Connection::new(db.clone());
      let ins = db.prepare("INSERT INTO t VALUES ($1, $2, $3)").unwrap(); bar.wait();
      for i in 1..=250i64 { let id = w * 100_000 + i; if txn { c.begin().unwrap(); }
        c.execute_prepared(&ins, &[Value::Int64(id), Value::Int64(id * 3), Value::Text("gc".into())]).unwrap(); if txn { c.commit().unwrap(); } } }) }).collect();
    for h in hs { h.join().unwrap(); }
    let check = |db: &Database| { let ic = db.verify_integrity(false); let s: HashSet<i64> = db.execute_sql("SELECT id FROM t;").unwrap().rows.iter().map(|r| match r[0] { Value::Int64(v) => v, _ => -1 }).collect(); (ic, 2000 - s.len()) };
    let (ic, l) = check(&db); let live = ic != ["ok"] || l > 0; if live { live_bad += 1; lost += l; if shown < 2 { shown += 1; println!("  it={it} LIVE lost={l} {ic:?}"); } }
    // Copy without a clean shutdown: recovery from WAL only.
    let q = format!("{d}/b.dtdb"); fs::copy(&p, &q).unwrap(); fs::copy(format!("{p}.dtwal"), format!("{q}.dtwal")).unwrap();
    let db2 = Database::open(&q, opts()).unwrap(); let (ic, l) = check(&db2); if ic != ["ok"] || l > 0 { re_bad += 1; if shown < 4 { shown += 1; println!("  it={it} RECOVERED lost={l} live_bad={live} {ic:?}"); } } }
  println!("mode={} iterations={n} live_bad={live_bad} live_lost={lost} recovered_bad={re_bad}", a[3]); let _ = fs::remove_dir_all(d); }
