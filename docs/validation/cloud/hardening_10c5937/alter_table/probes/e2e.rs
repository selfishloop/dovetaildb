// Writers own disjoint rows, remember the last acknowledged value and re-read rows while checkpoints run in a tiny pool.
use dovetail_common::Value; use dovetail_db::{Connection, Database, DatabaseOptions};
use std::{fs, sync::{atomic::{AtomicBool, Ordering::*}, Arc}, thread, time::Duration};
fn main() { let a: Vec<String> = std::env::args().collect(); let (d, n) = (&a[1], a[2].parse::<usize>().unwrap());
  let (mut bad, mut stale, mut wrong, mut errs, mut ops) = (0, 0u64, 0u64, 0u64, 0u64);
  for _ in 0..n { let _ = fs::remove_dir_all(d); fs::create_dir_all(d).unwrap(); let p = format!("{d}/a.dtdb");
    let opts = || DatabaseOptions { buffer_pool_pages: 64, sync_mode: dovetail_wal::SyncMode::Full, wal_checkpoint_threshold_bytes: 0, ..Default::default() };
    let db = Arc::new(Database::open(&p, opts()).unwrap()); let pad = "x".repeat(400);
    { let mut c = Connection::new(db.clone()); c.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, s TEXT);").unwrap();
      c.begin().unwrap(); for i in 0..20000i64 { c.execute_sql(&format!("INSERT INTO t VALUES ({i}, 0, '{pad}');")).unwrap(); } c.commit().unwrap(); db.checkpoint().unwrap(); }
    let stop = Arc::new(AtomicBool::new(false));
    let hs: Vec<_> = (0..4i64).map(|w| { let (db, stop) = (db.clone(), stop.clone()); thread::spawn(move || {
      let mut c = Connection::new(db); let mut exp = vec![0i64; 5000]; let mut x = 77u64 + w as u64; let (mut st, mut er, mut op) = (0u64, 0u64, 0u64);
      let mut rnd = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x % 5000) as usize };
      while !stop.load(Relaxed) { let k = rnd(); let id = w * 5000 + k as i64;
        match c.execute_sql(&format!("UPDATE t SET v = {} WHERE id = {id};", exp[k] + 1)) { Ok(r) if r.rows_affected == 1 => exp[k] += 1, _ => er += 1 } op += 1;
        for _ in 0..20 { let k = rnd(); match c.execute_sql(&format!("SELECT v FROM t WHERE id = {};", w * 5000 + k as i64)) {
          Ok(r) => if r.rows.len() != 1 || !matches!(r.rows[0][0], Value::Int64(v) if v == exp[k]) { st += 1 }, Err(_) => er += 1 } } }
      (exp, st, er, op) }) }).collect();
    for _ in 0..25 { thread::sleep(Duration::from_millis(40)); let _ = db.checkpoint(); }
    stop.store(true, Relaxed); let r: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect(); let mut b = 0;
    let _ = db.checkpoint(); drop(db); let db = Database::open(&p, opts()).unwrap();
    let rows = db.execute_sql("SELECT id, v FROM t;").unwrap().rows; if rows.len() != 20000 { b += 1 }
    for row in rows { if let (Value::Int64(i), Value::Int64(v)) = (&row[0], &row[1]) { if r[(*i / 5000) as usize].0[(*i % 5000) as usize] != *v { b += 1 } } }
    for (_, s, e, o) in &r { stale += s; errs += e; ops += o; b += s + e; } if db.verify_integrity(false) != ["ok"] { b += 1; }
    wrong += b; if b > 0 { bad += 1 } }
  println!("iterations={n} bad={bad} stale_reads={stale} errs={errs} total_mismatch={wrong} updates={ops}"); let _ = fs::remove_dir_all(d); }
