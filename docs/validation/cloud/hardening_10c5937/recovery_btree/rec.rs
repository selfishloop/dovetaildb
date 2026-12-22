// rec <db> <acks>: recover a crash image and compare it with the acknowledged ids.
use dovetail_common::Value; use dovetail_db::{Database, DatabaseOptions}; use std::collections::HashSet;
fn main() { let a: Vec<String> = std::env::args().collect(); let raw = std::fs::read(&a[2]).unwrap();
  let acks: HashSet<i64> = if raw.contains(&b'\n') { let s = String::from_utf8_lossy(&raw); let e = s.rfind('\n').unwrap(); s[..e].lines().map(|l| l.trim().parse().unwrap()).collect() }
    else { raw.chunks_exact(8).map(|c| i64::from_le_bytes(c.try_into().unwrap())).collect() };
  let db = Database::open(&a[1], DatabaseOptions { buffer_pool_pages: 2048, sync_mode: dovetail_wal::SyncMode::Full, wal_checkpoint_threshold_bytes: 0, ..Default::default() }).unwrap();
  let ic = db.verify_integrity(false); let ids: Vec<i64> = db.execute_sql("SELECT id FROM dur;").unwrap().rows.iter().map(|r| match r[0] { Value::Int64(v) => v, _ => -1 }).collect();
  let f: HashSet<i64> = ids.iter().copied().collect(); let lost = acks.iter().filter(|i| !f.contains(i)).count();
  let unreach = acks.iter().filter(|i| db.execute_sql(&format!("SELECT id FROM dur WHERE id = {i};")).unwrap().rows.len() != 1).count();
  println!("acked={} rows={} lost_in_scan={lost} lost_by_id={unreach} integrity={}", acks.len(), ids.len(), if ic == ["ok"] { "ok" } else { "BAD" }); }
