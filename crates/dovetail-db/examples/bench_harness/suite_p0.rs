use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{c_char, c_int};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_wal::SyncMode;

use crate::platform::{
    cleanup_db, current_process_memory, harness_p99_scale, harness_sqlite_cache_equal_total,
    harness_sqlite_writer_app_mutex, percentiles_ms, total_db_disk_bytes, Rng64, WorkerResult,
};
use crate::sqlite_ffi::{
    SqliteApi, SQLITE_BUSY, SQLITE_DONE, SQLITE_LOCKED, SQLITE_OK, SQLITE_ROW, SQLITE_TRANSIENT,
};

fn dt_opts(pages: usize, sync_full: bool, ckpt_bytes: u64) -> DatabaseOptions {
    DatabaseOptions {
        buffer_pool_pages: pages,
        sync_mode: if sync_full {
            SyncMode::Full
        } else {
            SyncMode::Normal
        },
        wal_checkpoint_threshold_bytes: ckpt_bytes,
        ..DatabaseOptions::default()
    }
}

pub fn run(scenario: &str, engine: &str, db_path: &Path) -> WorkerResult {
    match (scenario, engine) {
        ("stress_fault_injection", "dovetail") => fault_injection_dt(db_path),
        ("stress_fault_injection", "sqlite") => fault_injection_sq(db_path),
        ("stress_contended_oltp", "dovetail") => contended_oltp_dt(db_path),
        ("stress_contended_oltp", "sqlite") => contended_oltp_sq(db_path),
        ("stress_huge_txn_rollback", "dovetail") => huge_txn_rollback_dt(db_path),
        ("stress_huge_txn_rollback", "sqlite") => huge_txn_rollback_sq(db_path),
        ("stress_constraints_cascade", "dovetail") => constraints_cascade_dt(db_path),
        ("stress_constraints_cascade", "sqlite") => constraints_cascade_sq(db_path),
        _ => panic!("unknown p0 scenario/engine: {}/{}", scenario, engine),
    }
}

// ============================================================================
// #21 Fault Injection: Real OS Kill (TerminateProcess / SIGKILL) + Torn WAL Tail + Torn DWB
// ============================================================================

/// Child process entrypoint invoked via `--kill-target <dovetail|sqlite> <db_path> <ack_path>`.
/// Commits 2-leg atomic transactions under WAL+FULL, emits `ACK <tx_id>` ONLY after COMMIT returns Ok,
/// and stays running until the parent kills it mid-flight!
pub fn run_kill_target(engine: &str, db_path: &Path, ack_path: &Path) {
    let mut ack_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(ack_path)
        .expect("open ack file");
    let mut stdout = std::io::stdout();

    match engine {
        "dovetail" => {
            let db = Arc::new(Database::open(db_path, dt_opts(1024, true, 0)).unwrap());
            let mut conn = Connection::new(db.clone());
            conn.execute_sql(
                "CREATE TABLE ledger (id BIGINT PRIMARY KEY, tx_id BIGINT NOT NULL, leg BIGINT NOT NULL, payload TEXT NOT NULL)",
            )
            .unwrap();
            let ins = db
                .prepare("INSERT INTO ledger VALUES ($1, $2, $3, $4)")
                .unwrap();
            let p1 = Value::Text("debit_leg_durable_payload_0123456789abcdef".into());
            let p2 = Value::Text("credit_leg_durable_payload_0123456789abcdef".into());

            for tx_id in 1..=10_000i64 {
                conn.begin().unwrap();
                conn.execute_prepared(
                    &ins,
                    &[Value::Int64(tx_id * 2), Value::Int64(tx_id), Value::Int64(1), p1.clone()],
                )
                .unwrap();
                conn.execute_prepared(
                    &ins,
                    &[Value::Int64(tx_id * 2 + 1), Value::Int64(tx_id), Value::Int64(2), p2.clone()],
                )
                .unwrap();
                conn.commit().unwrap();
                writeln!(ack_file, "{}", tx_id).unwrap();
                ack_file.flush().unwrap();
                writeln!(stdout, "ACK {}", tx_id).unwrap();
                stdout.flush().unwrap();
            }
        }
        "sqlite" => {
            let api = SqliteApi::load_default().expect("sqlite3 library not found");
            unsafe {
                let db = api.open_wal(&db_path.to_string_lossy(), true, 16384, 0);
                api.exec_sql(
                    db,
                    "CREATE TABLE ledger (id INTEGER PRIMARY KEY, tx_id INTEGER NOT NULL, leg INTEGER NOT NULL, payload TEXT NOT NULL);",
                );
                let ins = api.prepare(db, "INSERT INTO ledger VALUES (?1, ?2, ?3, ?4);");
                let p1 = b"debit_leg_durable_payload_0123456789abcdef";
                let p2 = b"credit_leg_durable_payload_0123456789abcdef";
                for tx_id in 1..=10_000i64 {
                    api.exec_sql(db, "BEGIN IMMEDIATE;");
                    (api.bind_int64)(ins, 1, tx_id * 2);
                    (api.bind_int64)(ins, 2, tx_id);
                    (api.bind_int64)(ins, 3, 1);
                    (api.bind_text)(ins, 4, p1.as_ptr() as *const c_char, p1.len() as c_int, SQLITE_TRANSIENT);
                    assert_eq!((api.step)(ins), SQLITE_DONE);
                    (api.reset)(ins);

                    (api.bind_int64)(ins, 1, tx_id * 2 + 1);
                    (api.bind_int64)(ins, 2, tx_id);
                    (api.bind_int64)(ins, 3, 2);
                    (api.bind_text)(ins, 4, p2.as_ptr() as *const c_char, p2.len() as c_int, SQLITE_TRANSIENT);
                    assert_eq!((api.step)(ins), SQLITE_DONE);
                    (api.reset)(ins);

                    api.exec_sql(db, "COMMIT;");
                    writeln!(ack_file, "{}", tx_id).unwrap();
                    ack_file.flush().unwrap();
                    writeln!(stdout, "ACK {}", tx_id).unwrap();
                    stdout.flush().unwrap();
                }
            }
        }
        other => panic!("unknown kill-target engine: {}", other),
    }
}

fn run_kill_phase(engine: &str, db_path: &Path, target_acks: i64) -> BTreeSet<i64> {
    let ack_path = db_path.with_extension("acks");
    let _ = std::fs::remove_file(&ack_path);
    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(exe)
        .arg("--kill-target")
        .arg(engine)
        .arg(db_path)
        .arg(&ack_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn kill-target child");

    let mut acked = BTreeSet::new();
    let child_stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(child_stdout);
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        if let Some(rest) = line.trim().strip_prefix("ACK ") {
            if let Ok(tx_id) = rest.parse::<i64>() {
                acked.insert(tx_id);
                if tx_id >= target_acks {
                    // Hard OS kill mid-flight (TerminateProcess on Windows, SIGKILL on Unix)!
                    let _ = child.kill();
                    break;
                }
            }
        }
        line.clear();
    }
    let _ = child.wait();
    // Drain any buffered stdout lines written before kill took effect.
    line.clear();
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        if let Some(rest) = line.trim().strip_prefix("ACK ") {
            if let Ok(tx_id) = rest.parse::<i64>() {
                acked.insert(tx_id);
            }
        }
        line.clear();
    }
    if let Ok(content) = std::fs::read_to_string(&ack_path) {
        for l in content.lines() {
            if let Ok(tx_id) = l.trim().parse::<i64>() {
                acked.insert(tx_id);
            }
        }
    }
    let _ = std::fs::remove_file(&ack_path);
    assert!(
        acked.len() >= target_acks as usize,
        "kill-target for {} only committed {} < {} txns",
        engine,
        acked.len(),
        target_acks
    );
    acked
}

fn fault_injection_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let torn_src = db_path.with_extension("torn_src_dt");
    let torn_copy = db_path.with_extension("torn_copy_dt");
    cleanup_db(&torn_src);
    cleanup_db(&torn_copy);

    // Phase A: Real OS TerminateProcess/SIGKILL mid-flight during WAL+FULL commits
    let acked = run_kill_phase("dovetail", db_path, 120);

    let t0 = Instant::now();
    let db = Database::open(db_path, dt_opts(1024, true, 0)).unwrap();
    let rows = db
        .execute_sql("SELECT id, tx_id, leg FROM ledger ORDER BY id")
        .unwrap();
    let mut tx_legs: BTreeMap<i64, u8> = BTreeMap::new();
    for r in &rows.rows {
        let (Value::Int64(id), Value::Int64(tx_id), Value::Int64(leg)) = (&r[0], &r[1], &r[2]) else {
            panic!("unexpected row types");
        };
        let expected_id = if *leg == 1 { tx_id * 2 } else { tx_id * 2 + 1 };
        assert_eq!(*id, expected_id);
        *tx_legs.entry(*tx_id).or_insert(0) |= 1u8 << (*leg as u8);
    }
    let mut lost = 0usize;
    for &tx_id in &acked {
        if tx_legs.get(&tx_id).copied() != Some(0b110) {
            lost += 1;
        }
    }
    let mut torn = 0usize;
    for (&_tx_id, &mask) in &tx_legs {
        if mask != 0b110 {
            torn += 1;
        }
    }
    assert_eq!(lost, 0, "DovetailDB lost {} acknowledged WAL+FULL commits after OS kill!", lost);
    assert_eq!(torn, 0, "DovetailDB recovered {} torn/partial 2-leg txns after OS kill!", torn);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    let kill_rec_ms = t0.elapsed().as_secs_f64() * 1000.0;
    drop(db);

    // Phase B & C: Torn WAL Tail (37 garbage bytes at EOF) + Torn .dtdwb Doublewrite sidecar
    {
        let db_src = Arc::new(Database::open(&torn_src, dt_opts(1024, true, 0)).unwrap());
        let mut conn = Connection::new(db_src.clone());
        conn.execute_sql("CREATE TABLE safe (id BIGINT PRIMARY KEY, val BIGINT NOT NULL)")
            .unwrap();
        let ins = db_src.prepare("INSERT INTO safe VALUES ($1, $2)").unwrap();
        for batch in 0..10i64 {
            conn.begin().unwrap();
            for j in 1..=50i64 {
                let id = batch * 50 + j;
                conn.execute_prepared(&ins, &[Value::Int64(id), Value::Int64(id * 7)])
                    .unwrap();
            }
            conn.commit().unwrap();
        }
        std::fs::copy(&torn_src, &torn_copy).unwrap();
        std::fs::copy(
            format!("{}.dtwal", torn_src.display()),
            format!("{}.dtwal", torn_copy.display()),
        )
        .unwrap();
        drop(conn);
        drop(db_src);
    }
    // Inject torn half-frame bytes at WAL tail AND torn garbage doublewrite file
    {
        let mut wal_f = OpenOptions::new()
            .append(true)
            .open(format!("{}.dtwal", torn_copy.display()))
            .unwrap();
        wal_f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x00, 0xFF, 0x42, 0x13, 0x37, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x0F, 0x1E, 0x2D, 0x3C]).unwrap();
        wal_f.sync_all().unwrap();
        std::fs::write(
            format!("{}.dtdwb", torn_copy.display()),
            &[0x44, 0x54, 0x44, 0x57, 0x00, 0xFF, 0xAA, 0x55, 0x11, 0x22, 0x33, 0x44, 0x55],
        )
        .unwrap();
    }
    let t1 = Instant::now();
    let db_torn = Database::open(&torn_copy, dt_opts(1024, true, 0)).unwrap();
    let r = db_torn
        .execute_sql("SELECT COUNT(*), SUM(val) FROM safe")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Int64(500));
    assert_eq!(crate::platform::whole(&r.rows[0][1]), 500 * 501 / 2 * 7);
    assert_eq!(db_torn.verify_integrity(false), vec!["ok".to_string()]);
    let torn_rec_ms = t1.elapsed().as_secs_f64() * 1000.0;

    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    drop(db_torn);
    cleanup_db(db_path);
    cleanup_db(&torn_src);
    cleanup_db(&torn_copy);

    WorkerResult {
        elapsed_ms: kill_rec_ms + torn_rec_ms,
        aux_ms: torn_rec_ms,
        ops: (acked.len() as u64) + 500,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "kill_ack={} rec={:.1}ms lost=0 torn=0 wal_tail=OK dwb=OK integrity=OK",
            acked.len(),
            kill_rec_ms
        ),
    }
}

fn fault_injection_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let torn_src = db_path.with_extension("torn_src_sq");
    let torn_copy = db_path.with_extension("torn_copy_sq");
    cleanup_db(&torn_src);
    cleanup_db(&torn_copy);

    let acked = run_kill_phase("sqlite", db_path, 120);

    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let t0 = Instant::now();
        let db = api.open_wal(&db_path.to_string_lossy(), true, 16384, 0);
        let q = api.prepare(db, "SELECT id, tx_id, leg FROM ledger ORDER BY id;");
        let mut tx_legs: BTreeMap<i64, u8> = BTreeMap::new();
        while (api.step)(q) == SQLITE_ROW {
            let id = (api.column_int64)(q, 0);
            let tx_id = (api.column_int64)(q, 1);
            let leg = (api.column_int64)(q, 2);
            let expected_id = if leg == 1 { tx_id * 2 } else { tx_id * 2 + 1 };
            assert_eq!(id, expected_id);
            *tx_legs.entry(tx_id).or_insert(0) |= 1u8 << (leg as u8);
        }
        (api.finalize)(q);
        let mut lost = 0usize;
        for &tx_id in &acked {
            if tx_legs.get(&tx_id).copied() != Some(0b110) {
                lost += 1;
            }
        }
        let mut torn = 0usize;
        for (&_tx_id, &mask) in &tx_legs {
            if mask != 0b110 {
                torn += 1;
            }
        }
        assert_eq!(lost, 0, "SQLite lost {} commits after OS kill", lost);
        assert_eq!(torn, 0, "SQLite recovered {} torn txns after OS kill", torn);
        api.verify_integrity_ok(db);
        let kill_rec_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let disk = total_db_disk_bytes(db_path);
        (api.close)(db);

        // Phase B: Torn WAL Tail (37 garbage bytes appended to uncheckpointed -wal)
        let db_src = api.open_wal(&torn_src.to_string_lossy(), true, 16384, 0);
        api.exec_sql(db_src, "CREATE TABLE safe (id INTEGER PRIMARY KEY, val INTEGER NOT NULL);");
        api.exec_sql(db_src, "PRAGMA wal_checkpoint(TRUNCATE);");
        let ins = api.prepare(db_src, "INSERT INTO safe VALUES (?1, ?2);");
        for batch in 0..10i64 {
            api.exec_sql(db_src, "BEGIN IMMEDIATE;");
            for j in 1..=50i64 {
                let id = batch * 50 + j;
                (api.bind_int64)(ins, 1, id);
                (api.bind_int64)(ins, 2, id * 7);
                assert_eq!((api.step)(ins), SQLITE_DONE);
                (api.reset)(ins);
            }
            api.exec_sql(db_src, "COMMIT;");
        }
        std::fs::copy(&torn_src, &torn_copy).unwrap();
        std::fs::copy(
            format!("{}-wal", torn_src.display()),
            format!("{}-wal", torn_copy.display()),
        )
        .unwrap();
        (api.finalize)(ins);
        (api.close)(db_src);

        {
            let mut wal_f = OpenOptions::new()
                .append(true)
                .open(format!("{}-wal", torn_copy.display()))
                .unwrap();
            wal_f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x00, 0xFF, 0x42, 0x13, 0x37, 0x99, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x00, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x0F, 0x1E, 0x2D, 0x3C]).unwrap();
            wal_f.sync_all().unwrap();
        }
        let t1 = Instant::now();
        let db_torn = api.open_wal(&torn_copy.to_string_lossy(), true, 16384, 0);
        let qt = api.prepare(db_torn, "SELECT COUNT(*), SUM(val) FROM safe;");
        assert_eq!((api.step)(qt), SQLITE_ROW);
        assert_eq!((api.column_int64)(qt, 0), 500);
        assert_eq!((api.column_int64)(qt, 1), 500 * 501 / 2 * 7);
        (api.finalize)(qt);
        api.verify_integrity_ok(db_torn);
        let torn_rec_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let (live, peak, _) = current_process_memory();
        (api.close)(db_torn);
        cleanup_db(db_path);
        cleanup_db(&torn_src);
        cleanup_db(&torn_copy);

        WorkerResult {
            elapsed_ms: kill_rec_ms + torn_rec_ms,
            aux_ms: torn_rec_ms,
            ops: (acked.len() as u64) + 500,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!(
                "kill_ack={} rec={:.1}ms lost=0 torn=0 wal_tail=OK integrity=OK",
                acked.len(),
                kill_rec_ms
            ),
        }
    }
}

// ============================================================================
// #22 Contended OLTP: 8 Writers Hotspot Bank Transfers (32 Accounts, 80% Hotspot on 1..8)
// ============================================================================

const CONTENDED_ACCOUNTS: i64 = 32;
const INITIAL_BAL: i64 = 10_000;
const TOTAL_MONEY: i64 = CONTENDED_ACCOUNTS * INITIAL_BAL;

#[inline]
fn pick_hotspot_pair(rng: &mut Rng64) -> (i64, i64, i64) {
    let pick_one = |r: &mut Rng64| -> i64 {
        if r.range_u64(100) < 80 {
            1 + (r.range_u64(8) as i64)
        } else {
            1 + (r.range_u64(CONTENDED_ACCOUNTS as u64) as i64)
        }
    };
    let a = pick_one(rng);
    let mut b = pick_one(rng);
    if b == a {
        b = (a % CONTENDED_ACCOUNTS) + 1;
    }
    // Canonical lock order (min, max) avoids unnecessary self-induced ordering livelock while still exercising real conflict!
    let amt = 1 + (rng.range_u64(50) as i64);
    if a < b {
        (a, b, amt)
    } else {
        (b, a, -amt)
    }
}

fn contended_oltp_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    const WRITERS: usize = 8;
    let tx_per_writer = 60 * harness_p99_scale();

    let db = Arc::new(Database::open(db_path, dt_opts(4096, true, 0)).unwrap());
    {
        let mut c = Connection::new(db.clone());
        c.execute_sql("CREATE TABLE acct (id BIGINT PRIMARY KEY, bal BIGINT NOT NULL)")
            .unwrap();
        let ins = db.prepare("INSERT INTO acct VALUES ($1, $2)").unwrap();
        c.begin().unwrap();
        for id in 1..=CONTENDED_ACCOUNTS {
            c.execute_prepared(&ins, &[Value::Int64(id), Value::Int64(INITIAL_BAL)])
                .unwrap();
        }
        c.commit().unwrap();
        db.checkpoint().unwrap();
    }

    let sel_stmt = Arc::new(db.prepare("SELECT bal FROM acct WHERE id = $1").unwrap());
    let upd_stmt = Arc::new(
        db.prepare("UPDATE acct SET bal = $1 WHERE id = $2")
            .unwrap(),
    );
    let barrier = Arc::new(Barrier::new(WRITERS + 1));
    let syncs_before = db.io_stats().1.sync_calls;

    let mut handles = Vec::with_capacity(WRITERS);
    for w in 0..WRITERS {
        let db_c = db.clone();
        let sel_c = sel_stmt.clone();
        let upd_c = upd_stmt.clone();
        let bar = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let mut conn = Connection::new(db_c);
            let mut rng = Rng64::new(0xC047_E4D0 ^ ((w as u64 + 1) * 0x9E37_79B9));
            let mut lats = Vec::with_capacity(tx_per_writer);
            let mut retries: u64 = 0;

            bar.wait();
            for _ in 0..tx_per_writer {
                let (id1, id2, delta) = pick_hotspot_pair(&mut rng);
                let t_tx = Instant::now();
                let mut consec = 0u32;
                loop {
                    let res = (|| -> dovetail_common::Result<()> {
                        // READ COMMITTED, the default, would let a change between the reads and the updates get lost.
                        conn.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ")?;
                        let r1 = conn.execute_prepared(&sel_c, &[Value::Int64(id1)])?;
                        let r2 = conn.execute_prepared(&sel_c, &[Value::Int64(id2)])?;
                        let b1 = match r1.rows[0][0] {
                            Value::Int64(v) => v,
                            _ => unreachable!(),
                        };
                        let b2 = match r2.rows[0][0] {
                            Value::Int64(v) => v,
                            _ => unreachable!(),
                        };
                        conn.execute_prepared(&upd_c, &[Value::Int64(b1 - delta), Value::Int64(id1)])?;
                        conn.execute_prepared(&upd_c, &[Value::Int64(b2 + delta), Value::Int64(id2)])?;
                        conn.commit()
                    })();
                    match res {
                        Ok(()) => {
                            lats.push(t_tx.elapsed().as_secs_f64() * 1000.0);
                            break;
                        }
                        Err(_) => {
                            let _ = conn.rollback();
                            retries += 1;
                            consec += 1;
                            if consec <= 4 {
                                std::thread::yield_now();
                            } else {
                                let backoff_us = ((consec as u64).min(20) * 50)
                                    + rng.range_u64(150);
                                std::thread::sleep(Duration::from_micros(backoff_us));
                            }
                        }
                    }
                }
            }
            (lats, retries)
        }));
    }

    barrier.wait();
    let t0 = Instant::now();
    let mut all_lats = Vec::with_capacity(WRITERS * tx_per_writer);
    let mut total_retries: u64 = 0;
    for h in handles {
        let (l, r) = h.join().unwrap();
        all_lats.extend(l);
        total_retries += r;
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let syncs_used = db.io_stats().1.sync_calls.saturating_sub(syncs_before);
    let (p50, p95, p99) = percentiles_ms(&mut all_lats);

    db.checkpoint().unwrap();
    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    drop(db);

    // Reopen + verify conservation of money invariant + deep integrity
    let db2 = Database::open(db_path, dt_opts(4096, true, 0)).unwrap();
    let chk = db2
        .execute_sql("SELECT COUNT(*), SUM(bal) FROM acct")
        .unwrap();
    assert_eq!(chk.rows[0][0], Value::Int64(CONTENDED_ACCOUNTS));
    assert_eq!(
        crate::platform::whole(&chk.rows[0][1]),
        TOTAL_MONEY,
        "MONEY CONSERVATION VIOLATED in DovetailDB contended OLTP!"
    );
    assert_eq!(db2.verify_integrity(false), vec!["ok".to_string()]);
    drop(db2);
    cleanup_db(db_path);

    let committed = (WRITERS * tx_per_writer) as u64;
    WorkerResult {
        elapsed_ms,
        aux_ms: total_retries as f64,
        ops: committed,
        p50_ms: p50,
        p95_ms: p95,
        p99_ms: p99,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!(
            "ok={} retries={} p99={:.2}ms syncs={} sum={}",
            committed, total_retries, p99, syncs_used, TOTAL_MONEY
        ),
    }
}

fn contended_oltp_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    const WRITERS: usize = 8;
    let tx_per_writer = 60 * harness_p99_scale();
    let cache_kib = if harness_sqlite_cache_equal_total() {
        (65536 / WRITERS as i64).max(1024)
    } else {
        65536
    };
    let use_app_mutex = harness_sqlite_writer_app_mutex();

    let api = Arc::new(SqliteApi::load_default().expect("sqlite3 library not found"));
    let db_str = db_path.to_string_lossy().into_owned();
    unsafe {
        let init = api.open_wal(&db_str, true, 65536, 0);
        api.exec_sql(init, "CREATE TABLE acct (id INTEGER PRIMARY KEY, bal INTEGER NOT NULL);");
        api.exec_sql(init, "BEGIN IMMEDIATE;");
        let ins = api.prepare(init, "INSERT INTO acct VALUES (?1, ?2);");
        for id in 1..=CONTENDED_ACCOUNTS {
            (api.bind_int64)(ins, 1, id);
            (api.bind_int64)(ins, 2, INITIAL_BAL);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(init, "COMMIT;");
        api.exec_sql(init, "PRAGMA wal_checkpoint(TRUNCATE);");
        (api.finalize)(ins);
        (api.close)(init);
    }

    let barrier = Arc::new(Barrier::new(WRITERS + 1));
    let app_lock: Option<Arc<Mutex<()>>> = if use_app_mutex {
        Some(Arc::new(Mutex::new(())))
    } else {
        None
    };

    let mut handles = Vec::with_capacity(WRITERS);
    for w in 0..WRITERS {
        let api_c = api.clone();
        let path_c = db_str.clone();
        let bar = barrier.clone();
        let lock_c = app_lock.clone();
        handles.push(std::thread::spawn(move || unsafe {
            let conn = api_c.open_wal(&path_c, true, cache_kib, 0);
            if use_app_mutex {
                (api_c.busy_timeout)(conn, 60_000);
            } else {
                // Short busy_timeout + explicit retry loop so we also count real lock contention retries!
                (api_c.busy_timeout)(conn, 5);
            }
            let sel = api_c.prepare(conn, "SELECT bal FROM acct WHERE id = ?1;");
            let upd = api_c.prepare(conn, "UPDATE acct SET bal = ?1 WHERE id = ?2;");
            let mut rng = Rng64::new(0xC047_E4D0 ^ ((w as u64 + 1) * 0x9E37_79B9));
            let mut lats = Vec::with_capacity(tx_per_writer);
            let mut retries: u64 = 0;

            bar.wait();
            for _ in 0..tx_per_writer {
                let (id1, id2, delta) = pick_hotspot_pair(&mut rng);
                let t_tx = Instant::now();
                loop {
                    let _guard = lock_c.as_ref().map(|m| m.lock().unwrap());
                    let rc_beg = api_c.exec_sql_rc(conn, "BEGIN IMMEDIATE;");
                    if rc_beg == SQLITE_BUSY || rc_beg == SQLITE_LOCKED {
                        retries += 1;
                        std::thread::yield_now();
                        continue;
                    }
                    assert_eq!(rc_beg, SQLITE_OK);

                    (api_c.bind_int64)(sel, 1, id1);
                    assert_eq!((api_c.step)(sel), SQLITE_ROW);
                    let b1 = (api_c.column_int64)(sel, 0);
                    (api_c.reset)(sel);

                    (api_c.bind_int64)(sel, 1, id2);
                    assert_eq!((api_c.step)(sel), SQLITE_ROW);
                    let b2 = (api_c.column_int64)(sel, 0);
                    (api_c.reset)(sel);

                    (api_c.bind_int64)(upd, 1, b1 - delta);
                    (api_c.bind_int64)(upd, 2, id1);
                    let rc_u1 = (api_c.step)(upd);
                    (api_c.reset)(upd);
                    if rc_u1 == SQLITE_BUSY || rc_u1 == SQLITE_LOCKED {
                        let _ = api_c.exec_sql_rc(conn, "ROLLBACK;");
                        retries += 1;
                        continue;
                    }
                    assert_eq!(rc_u1, SQLITE_DONE);

                    (api_c.bind_int64)(upd, 1, b2 + delta);
                    (api_c.bind_int64)(upd, 2, id2);
                    let rc_u2 = (api_c.step)(upd);
                    (api_c.reset)(upd);
                    if rc_u2 == SQLITE_BUSY || rc_u2 == SQLITE_LOCKED {
                        let _ = api_c.exec_sql_rc(conn, "ROLLBACK;");
                        retries += 1;
                        continue;
                    }
                    assert_eq!(rc_u2, SQLITE_DONE);

                    let rc_cmt = api_c.exec_sql_rc(conn, "COMMIT;");
                    if rc_cmt == SQLITE_BUSY || rc_cmt == SQLITE_LOCKED {
                        let _ = api_c.exec_sql_rc(conn, "ROLLBACK;");
                        retries += 1;
                        continue;
                    }
                    assert_eq!(rc_cmt, SQLITE_OK);
                    lats.push(t_tx.elapsed().as_secs_f64() * 1000.0);
                    break;
                }
            }
            (api_c.finalize)(sel);
            (api_c.finalize)(upd);
            (api_c.close)(conn);
            (lats, retries)
        }));
    }

    barrier.wait();
    let t0 = Instant::now();
    let mut all_lats = Vec::with_capacity(WRITERS * tx_per_writer);
    let mut total_retries: u64 = 0;
    for h in handles {
        let (l, r) = h.join().unwrap();
        all_lats.extend(l);
        total_retries += r;
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (p50, p95, p99) = percentiles_ms(&mut all_lats);

    unsafe {
        let ver = api.open_wal(&db_str, true, 65536, 0);
        api.exec_sql(ver, "PRAGMA wal_checkpoint(TRUNCATE);");
        let q = api.prepare(ver, "SELECT COUNT(*), SUM(bal) FROM acct;");
        assert_eq!((api.step)(q), SQLITE_ROW);
        assert_eq!((api.column_int64)(q, 0), CONTENDED_ACCOUNTS);
        assert_eq!((api.column_int64)(q, 1), TOTAL_MONEY);
        (api.finalize)(q);
        api.verify_integrity_ok(ver);
        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.close)(ver);
        cleanup_db(db_path);

        let committed = (WRITERS * tx_per_writer) as u64;
        WorkerResult {
            elapsed_ms,
            aux_ms: total_retries as f64,
            ops: committed,
            p50_ms: p50,
            p95_ms: p95,
            p99_ms: p99,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!(
                "{} ok={} retries={} p99={:.2}ms sum={}",
                if use_app_mutex { "app-mutex" } else { "busy-retry" },
                committed,
                total_retries,
                p99,
                TOTAL_MONEY
            ),
        }
    }
}

// ============================================================================
// #23 Huge Transaction (> 3x Buffer Pool) Rollback + Commit (16 MiB Pool, ~50 MiB Single Txn)
// ============================================================================

const HUGE_BASE_ROWS: i64 = 10_000;
const HUGE_TXN_ROWS: i64 = 45_000; // 45,000 * ~1.1 KiB ~= 50 MiB (> 3x the 16 MiB pool!)

fn make_1k_payload(id: i64, phase: &str) -> String {
    let prefix = format!("huge_txn_{}_{:08}_", phase, id);
    let mut s = String::with_capacity(1100);
    s.push_str(&prefix);
    while s.len() < 1080 {
        s.push_str("0123456789abcdef_payload_block_xyz_");
    }
    s.truncate(1080);
    s
}

fn huge_txn_rollback_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let base_sum: i64 = HUGE_BASE_ROWS * (HUGE_BASE_ROWS + 1) / 2 * 3;
    let cmt_sum: i64 = (1..=HUGE_TXN_ROWS).map(|i| (200_000 + i) * 3).sum();

    let db = Arc::new(Database::open(db_path, dt_opts(1024, false, 0)).unwrap()); // strict 16 MiB pool
    let mut conn = Connection::new(db.clone());
    conn.execute_sql("CREATE TABLE bigtx (id BIGINT PRIMARY KEY, val BIGINT NOT NULL, body TEXT NOT NULL)")
        .unwrap();
    let ins = db
        .prepare("INSERT INTO bigtx VALUES ($1, $2, $3)")
        .unwrap();

    // Baseline 10,000 rows
    conn.begin().unwrap();
    for i in 1..=HUGE_BASE_ROWS {
        conn.execute_prepared(
            &ins,
            &[Value::Int64(i), Value::Int64(i * 3), Value::Text(format!("base_row_{:06}", i))],
        )
        .unwrap();
    }
    conn.commit().unwrap();
    db.checkpoint().unwrap();

    // Phase A: Single ~50 MiB Transaction -> ROLLBACK!
    let t_rb = Instant::now();
    conn.begin().unwrap();
    for i in 1..=HUGE_TXN_ROWS {
        let id = 100_000 + i;
        conn.execute_prepared(
            &ins,
            &[Value::Int64(id), Value::Int64(id * 3), Value::Text(make_1k_payload(id, "rb"))],
        )
        .unwrap();
    }
    conn.rollback().unwrap();
    let rb_ms = t_rb.elapsed().as_secs_f64() * 1000.0;

    let chk_rb = conn
        .execute_sql("SELECT COUNT(*), SUM(val) FROM bigtx")
        .unwrap();
    assert_eq!(chk_rb.rows[0][0], Value::Int64(HUGE_BASE_ROWS));
    assert_eq!(crate::platform::whole(&chk_rb.rows[0][1]), base_sum);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);

    // Phase B: Single ~50 MiB Transaction -> COMMIT + Checkpoint!
    let t_cmt = Instant::now();
    conn.begin().unwrap();
    for i in 1..=HUGE_TXN_ROWS {
        let id = 200_000 + i;
        conn.execute_prepared(
            &ins,
            &[Value::Int64(id), Value::Int64(id * 3), Value::Text(make_1k_payload(id, "cmt"))],
        )
        .unwrap();
    }
    conn.commit().unwrap();
    db.checkpoint().unwrap();
    let cmt_ms = t_cmt.elapsed().as_secs_f64() * 1000.0;

    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    drop(conn);
    drop(db);

    // Reopen & verify exact state + deep integrity
    let db2 = Database::open(db_path, dt_opts(1024, false, 0)).unwrap();
    let chk_cmt = db2
        .execute_sql("SELECT COUNT(*), SUM(val) FROM bigtx")
        .unwrap();
    assert_eq!(chk_cmt.rows[0][0], Value::Int64(HUGE_BASE_ROWS + HUGE_TXN_ROWS));
    assert_eq!(crate::platform::whole(&chk_cmt.rows[0][1]), base_sum + cmt_sum);
    assert_eq!(db2.verify_integrity(false), vec!["ok".to_string()]);
    drop(db2);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms: rb_ms + cmt_ms,
        aux_ms: rb_ms,
        ops: (HUGE_TXN_ROWS * 2) as u64,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!("rb={:.1}ms cmt={:.1}ms 50MiB/16MiB ok", rb_ms, cmt_ms),
    }
}

fn huge_txn_rollback_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let base_sum: i64 = HUGE_BASE_ROWS * (HUGE_BASE_ROWS + 1) / 2 * 3;
    let cmt_sum: i64 = (1..=HUGE_TXN_ROWS).map(|i| (200_000 + i) * 3).sum();

    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 16384, 0); // strict 16 MiB pool
        api.exec_sql(
            db,
            "CREATE TABLE bigtx (id INTEGER PRIMARY KEY, val INTEGER NOT NULL, body TEXT NOT NULL);",
        );
        let ins = api.prepare(db, "INSERT INTO bigtx VALUES (?1, ?2, ?3);");

        api.exec_sql(db, "BEGIN IMMEDIATE;");
        for i in 1..=HUGE_BASE_ROWS {
            let b = format!("base_row_{:06}", i);
            (api.bind_int64)(ins, 1, i);
            (api.bind_int64)(ins, 2, i * 3);
            (api.bind_text)(ins, 3, b.as_ptr() as *const c_char, b.len() as c_int, SQLITE_TRANSIENT);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(db, "COMMIT;");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");

        // Phase A: Single ~50 MiB Transaction -> ROLLBACK!
        let t_rb = Instant::now();
        api.exec_sql(db, "BEGIN IMMEDIATE;");
        for i in 1..=HUGE_TXN_ROWS {
            let id = 100_000 + i;
            let b = make_1k_payload(id, "rb");
            (api.bind_int64)(ins, 1, id);
            (api.bind_int64)(ins, 2, id * 3);
            (api.bind_text)(ins, 3, b.as_ptr() as *const c_char, b.len() as c_int, SQLITE_TRANSIENT);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(db, "ROLLBACK;");
        let rb_ms = t_rb.elapsed().as_secs_f64() * 1000.0;

        let q = api.prepare(db, "SELECT COUNT(*), SUM(val) FROM bigtx;");
        assert_eq!((api.step)(q), SQLITE_ROW);
        assert_eq!((api.column_int64)(q, 0), HUGE_BASE_ROWS);
        assert_eq!((api.column_int64)(q, 1), base_sum);
        (api.reset)(q);
        api.verify_integrity_ok(db);

        // Phase B: Single ~50 MiB Transaction -> COMMIT + Checkpoint!
        let t_cmt = Instant::now();
        api.exec_sql(db, "BEGIN IMMEDIATE;");
        for i in 1..=HUGE_TXN_ROWS {
            let id = 200_000 + i;
            let b = make_1k_payload(id, "cmt");
            (api.bind_int64)(ins, 1, id);
            (api.bind_int64)(ins, 2, id * 3);
            (api.bind_text)(ins, 3, b.as_ptr() as *const c_char, b.len() as c_int, SQLITE_TRANSIENT);
            assert_eq!((api.step)(ins), SQLITE_DONE);
            (api.reset)(ins);
        }
        api.exec_sql(db, "COMMIT;");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let cmt_ms = t_cmt.elapsed().as_secs_f64() * 1000.0;

        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        (api.finalize)(ins);
        (api.finalize)(q);
        (api.close)(db);

        // Reopen & verify
        let db2 = api.open_wal(&db_path.to_string_lossy(), false, 16384, 0);
        let q2 = api.prepare(db2, "SELECT COUNT(*), SUM(val) FROM bigtx;");
        assert_eq!((api.step)(q2), SQLITE_ROW);
        assert_eq!((api.column_int64)(q2, 0), HUGE_BASE_ROWS + HUGE_TXN_ROWS);
        assert_eq!((api.column_int64)(q2, 1), base_sum + cmt_sum);
        (api.finalize)(q2);
        api.verify_integrity_ok(db2);
        (api.close)(db2);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms: rb_ms + cmt_ms,
            aux_ms: rb_ms,
            ops: (HUGE_TXN_ROWS * 2) as u64,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("rb={:.1}ms cmt={:.1}ms 50MiB/16MiB ok", rb_ms, cmt_ms),
        }
    }
}

// ============================================================================
// #24 Relational Constraints & Trigger Cost (UNIQUE + CHECK + FK CASCADE + AFTER INSERT TRIGGER)
// ============================================================================

const CONSTR_PARENTS: i64 = 2_000;
const CONSTR_CHILDREN_PER_PARENT: i64 = 10; // 20,000 children + 20,000 trigger audit rows

fn constraints_cascade_dt(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let db = Arc::new(Database::open(db_path, dt_opts(4096, false, 0)).unwrap());
    let mut conn = Connection::new(db.clone());
    conn.execute_sql(
        "CREATE TABLE parents (id BIGINT PRIMARY KEY, code TEXT UNIQUE NOT NULL, budget BIGINT NOT NULL CHECK (budget >= 0))",
    )
    .unwrap();
    conn.execute_sql(
        "CREATE TABLE children (id BIGINT PRIMARY KEY, parent_id BIGINT NOT NULL REFERENCES parents(id) ON DELETE CASCADE, amount BIGINT NOT NULL CHECK (amount > 0))",
    )
    .unwrap();
    conn.execute_sql("CREATE INDEX idx_children_parent ON children(parent_id)")
        .unwrap();
    conn.execute_sql(
        "CREATE TABLE audit_log (id BIGINT PRIMARY KEY, parent_id BIGINT NOT NULL, amt BIGINT NOT NULL)",
    )
    .unwrap();
    conn.execute_sql(
        "CREATE TRIGGER trg_child_ins AFTER INSERT ON children FOR EACH ROW
         BEGIN
             INSERT INTO audit_log (id, parent_id, amt) VALUES (NEW.id, NEW.parent_id, NEW.amount);
         END",
    )
    .unwrap();

    let ins_p = db.prepare("INSERT INTO parents VALUES ($1, $2, $3)").unwrap();
    let ins_c = db.prepare("INSERT INTO children VALUES ($1, $2, $3)").unwrap();

    let t0 = Instant::now();
    // 1. Insert 2,000 parents + 20,000 children (firing UNIQUE, CHECK, FK, index, and AFTER INSERT trigger)
    let mut cid = 1i64;
    for batch_start in (1..=CONSTR_PARENTS).step_by(200) {
        let batch_end = (batch_start + 199).min(CONSTR_PARENTS);
        conn.begin().unwrap();
        for pid in batch_start..=batch_end {
            conn.execute_prepared(
                &ins_p,
                &[Value::Int64(pid), Value::Text(format!("P{:06}", pid)), Value::Int64(10_000)],
            )
            .unwrap();
            for _ in 0..CONSTR_CHILDREN_PER_PARENT {
                conn.execute_prepared(
                    &ins_c,
                    &[Value::Int64(cid), Value::Int64(pid), Value::Int64(100 + (cid % 50))],
                )
                .unwrap();
                cid += 1;
            }
        }
        conn.commit().unwrap();
    }
    let ins_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // 2. Verify all 4 constraint violation classes are rejected cleanly
    let mut rejected = 0;
    if conn.execute_sql("INSERT INTO parents VALUES (99999, 'P000001', 500)").is_err() {
        rejected += 1; // UNIQUE violation
    }
    if conn.execute_sql("INSERT INTO parents VALUES (99998, 'P099998', -5)").is_err() {
        rejected += 1; // CHECK violation on parent
    }
    if conn.execute_sql("INSERT INTO children VALUES (999999, 999999, 50)").is_err() {
        rejected += 1; // FK violation
    }
    if conn.execute_sql("INSERT INTO children VALUES (999998, 1, 0)").is_err() {
        rejected += 1; // CHECK violation on child
    }
    assert_eq!(rejected, 4, "DovetailDB failed to reject all 4 constraint violations (got {})", rejected);

    // 3. Delete half the parents -> ON DELETE CASCADE removes 10,000 children
    let t_del = Instant::now();
    conn.begin().unwrap();
    conn.execute_sql("DELETE FROM parents WHERE id <= 1000")
        .unwrap();
    conn.commit().unwrap();
    db.checkpoint().unwrap();
    let del_ms = t_del.elapsed().as_secs_f64() * 1000.0;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let p_cnt = conn.execute_sql("SELECT COUNT(*) FROM parents").unwrap();
    let c_cnt = conn.execute_sql("SELECT COUNT(*) FROM children").unwrap();
    let a_cnt = conn.execute_sql("SELECT COUNT(*) FROM audit_log").unwrap();
    let orph = conn
        .execute_sql("SELECT COUNT(*) FROM children WHERE parent_id <= 1000")
        .unwrap();
    assert_eq!(p_cnt.rows[0][0], Value::Int64(1_000));
    assert_eq!(c_cnt.rows[0][0], Value::Int64(10_000));
    assert_eq!(a_cnt.rows[0][0], Value::Int64(20_000));
    assert_eq!(orph.rows[0][0], Value::Int64(0));

    let (live, peak, _) = current_process_memory();
    let disk = total_db_disk_bytes(db_path);
    assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
    drop(conn);
    drop(db);
    cleanup_db(db_path);

    WorkerResult {
        elapsed_ms,
        aux_ms: del_ms,
        ops: (CONSTR_PARENTS + CONSTR_PARENTS * CONSTR_CHILDREN_PER_PARENT + 1000) as u64,
        p50_ms: 0.0,
        p95_ms: 0.0,
        p99_ms: 0.0,
        disk_bytes: disk,
        live_rss_bytes: live,
        peak_rss_bytes: peak,
        note: format!("ins={:.1}ms cascade={:.1}ms rej=4/4 p=1k c=10k aud=20k", ins_ms, del_ms),
    }
}

fn constraints_cascade_sq(db_path: &Path) -> WorkerResult {
    cleanup_db(db_path);
    let api = SqliteApi::load_default().expect("sqlite3 library not found");
    unsafe {
        let db = api.open_wal(&db_path.to_string_lossy(), false, 65536, 0);
        api.exec_sql(db, "PRAGMA foreign_keys = ON;");
        api.exec_sql(
            db,
            "CREATE TABLE parents (id INTEGER PRIMARY KEY, code TEXT UNIQUE NOT NULL, budget INTEGER NOT NULL CHECK (budget >= 0));",
        );
        api.exec_sql(
            db,
            "CREATE TABLE children (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL REFERENCES parents(id) ON DELETE CASCADE, amount INTEGER NOT NULL CHECK (amount > 0));",
        );
        api.exec_sql(db, "CREATE INDEX idx_children_parent ON children(parent_id);");
        api.exec_sql(
            db,
            "CREATE TABLE audit_log (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL, amt INTEGER NOT NULL);",
        );
        api.exec_sql(
            db,
            "CREATE TRIGGER trg_child_ins AFTER INSERT ON children FOR EACH ROW
             BEGIN
                 INSERT INTO audit_log (id, parent_id, amt) VALUES (NEW.id, NEW.parent_id, NEW.amount);
             END;",
        );

        let ins_p = api.prepare(db, "INSERT INTO parents VALUES (?1, ?2, ?3);");
        let ins_c = api.prepare(db, "INSERT INTO children VALUES (?1, ?2, ?3);");

        let t0 = Instant::now();
        let mut cid = 1i64;
        for batch_start in (1..=CONSTR_PARENTS).step_by(200) {
            let batch_end = (batch_start + 199).min(CONSTR_PARENTS);
            api.exec_sql(db, "BEGIN IMMEDIATE;");
            for pid in batch_start..=batch_end {
                let code = format!("P{:06}", pid);
                (api.bind_int64)(ins_p, 1, pid);
                (api.bind_text)(ins_p, 2, code.as_ptr() as *const c_char, code.len() as c_int, SQLITE_TRANSIENT);
                (api.bind_int64)(ins_p, 3, 10_000);
                assert_eq!((api.step)(ins_p), SQLITE_DONE);
                (api.reset)(ins_p);
                for _ in 0..CONSTR_CHILDREN_PER_PARENT {
                    (api.bind_int64)(ins_c, 1, cid);
                    (api.bind_int64)(ins_c, 2, pid);
                    (api.bind_int64)(ins_c, 3, 100 + (cid % 50));
                    assert_eq!((api.step)(ins_c), SQLITE_DONE);
                    (api.reset)(ins_c);
                    cid += 1;
                }
            }
            api.exec_sql(db, "COMMIT;");
        }
        let ins_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let mut rejected = 0;
        if api.exec_sql_rc(db, "INSERT INTO parents VALUES (99999, 'P000001', 500);") != SQLITE_OK {
            rejected += 1;
        }
        if api.exec_sql_rc(db, "INSERT INTO parents VALUES (99998, 'P099998', -5);") != SQLITE_OK {
            rejected += 1;
        }
        if api.exec_sql_rc(db, "INSERT INTO children VALUES (999999, 999999, 50);") != SQLITE_OK {
            rejected += 1;
        }
        if api.exec_sql_rc(db, "INSERT INTO children VALUES (999998, 1, 0);") != SQLITE_OK {
            rejected += 1;
        }
        assert_eq!(rejected, 4, "SQLite failed to reject all 4 constraint violations (got {})", rejected);

        let t_del = Instant::now();
        api.exec_sql(db, "BEGIN IMMEDIATE;");
        api.exec_sql(db, "DELETE FROM parents WHERE id <= 1000;");
        api.exec_sql(db, "COMMIT;");
        api.exec_sql(db, "PRAGMA wal_checkpoint(TRUNCATE);");
        let del_ms = t_del.elapsed().as_secs_f64() * 1000.0;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let count_of = |sql: &str| -> i64 {
            let q = api.prepare(db, sql);
            assert_eq!((api.step)(q), SQLITE_ROW);
            let v = (api.column_int64)(q, 0);
            (api.finalize)(q);
            v
        };
        assert_eq!(count_of("SELECT COUNT(*) FROM parents;"), 1_000);
        assert_eq!(count_of("SELECT COUNT(*) FROM children;"), 10_000);
        assert_eq!(count_of("SELECT COUNT(*) FROM audit_log;"), 20_000);
        assert_eq!(count_of("SELECT COUNT(*) FROM children WHERE parent_id <= 1000;"), 0);

        let (live, peak, _) = current_process_memory();
        let disk = total_db_disk_bytes(db_path);
        api.verify_integrity_ok(db);
        (api.finalize)(ins_p);
        (api.finalize)(ins_c);
        (api.close)(db);
        cleanup_db(db_path);

        WorkerResult {
            elapsed_ms,
            aux_ms: del_ms,
            ops: (CONSTR_PARENTS + CONSTR_PARENTS * CONSTR_CHILDREN_PER_PARENT + 1000) as u64,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            disk_bytes: disk,
            live_rss_bytes: live,
            peak_rss_bytes: peak,
            note: format!("ins={:.1}ms cascade={:.1}ms rej=4/4 p=1k c=10k aud=20k", ins_ms, del_ms),
        }
    }
}
