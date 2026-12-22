use dovetail_db::{Connection, Database, DatabaseOptions};
use std::{fs, sync::{atomic::{AtomicBool, Ordering::*}, Arc}, thread, time::Duration};
fn main() { let d = std::env::args().nth(1).unwrap(); let n: usize = std::env::args().nth(2).unwrap().parse().unwrap();
  let a: Vec<String> = std::env::args().collect(); let pool: usize = a[3].parse().unwrap(); let ck: bool = a[4]=="ck"; let nw: i64 = a[5].parse().unwrap(); let mut lost = 0i64; let mut nerr = 0; let mut bad = 0;
  for it in 0..n { let _ = fs::remove_dir_all(&d); fs::create_dir_all(&d).unwrap(); let p = format!("{d}/a.dtdb");
    let opts = || DatabaseOptions { buffer_pool_pages: pool, sync_mode: dovetail_wal::SyncMode::Full, wal_checkpoint_threshold_bytes: if ck { 1 << 20 } else { 0 }, ..Default::default() };
    let db = Arc::new(Database::open(&p, opts()).unwrap()); let pad = "x".repeat(400);
    let mut c = Connection::new(db.clone()); c.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, s TEXT);").unwrap();
    c.begin().unwrap(); for i in 0..20000i64 { c.execute_sql(&format!("INSERT INTO t VALUES ({i}, 0, '{pad}');")).unwrap(); } c.commit().unwrap(); db.checkpoint().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let hs: Vec<_> = (0..nw).map(|w| { let (db, stop, pad) = (db.clone(), stop.clone(), pad.clone()); thread::spawn(move || {
      let mut c = Connection::new(db); let (mut ok, mut k) = (0i64, 0i64); let mut errs = vec![];
      while !stop.load(Relaxed) { let id = w * (20000 / nw) + (k * 37) % (20000 / nw); k += 1;
        match c.execute_sql(&format!("UPDATE t SET v = v + 1, s = '{pad}' WHERE id = {id};")) { Ok(_) => ok += 1, Err(e) => { if errs.len() < 3 { errs.push(format!("w{w} id={id}: {e:?}")); } } } }
      (ok, errs) }) }).collect();
    for _ in 0..6 { thread::sleep(Duration::from_millis(250)); if ck { let _ = db.checkpoint(); } }
    stop.store(true, Relaxed); let (mut ok, mut errs) = (0, vec![]); for h in hs { match h.join() { Ok((o, e)) => { ok += o; errs.extend(e) } Err(_) => errs.push("PANIC".into()) } }
    let q = |db: &Database| format!("{:?}", db.execute_sql("SELECT COUNT(*), SUM(v) FROM t;").map(|r| r.rows));
    let ck2 = format!("{:?}", db.checkpoint()); let ic = db.verify_integrity(false); let live = q(&db); drop(c); drop(db);
    let re = match Database::open(&p, opts()) { Ok(db) => format!("ic={:?} {}", db.verify_integrity(false), q(&db)), Err(e) => format!("OPEN {e:?}") };
    let want = format!("Int64({ok})");
    if !errs.is_empty() || ic != ["ok"] || !live.contains(&want) || !re.contains("ic=[\"ok\"]") || !re.contains(&want) { bad += 1;
      let t = |s: String| s.chars().take(500).collect::<String>();
      nerr += errs.len(); for e in errs.iter().take(2) { println!("ERR {}", t(e.clone())); }
      if let Some(x) = live.split("Int64(").nth(2).and_then(|x| x.split(')').next()).and_then(|x| x.parse::<i64>().ok()) { lost += ok - x; } let _ = (&ck2, &re); } }
  println!("pool={pool} ckpt={ck} writers={nw} iterations={n} bad={bad} lost={lost} errs={nerr}"); let _ = fs::remove_dir_all(&d); }
