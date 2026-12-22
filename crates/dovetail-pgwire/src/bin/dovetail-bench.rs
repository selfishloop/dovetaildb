//! Unified `dovetail-bench` CLI — Benchmark Execution Profiles (§4) & Smart Git-Diff Regression Selector (§5).
//!
//! Zero external dependencies; orchestrates DovetailDB's native embedded tests, C-ABI FFI checks,
//! 30-scenario embedded/SQLite `bench_harness`, and 24-scenario PG Wire `pgwire_bench` (#29-#53).

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_pgwire::{PgServerConfig, PgWireServer};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BenchProfile {
    Smoke,
    Quick,
    Full,
    Exhaustive,
    Soak,
}

impl BenchProfile {
    fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "smoke" => Some(Self::Smoke),
            "quick" => Some(Self::Quick),
            "full" => Some(Self::Full),
            "exhaustive" => Some(Self::Exhaustive),
            "soak" => Some(Self::Soak),
            _ => None,
        }
    }

    fn as_str(&self) -> &'static str {
        match self {
            Self::Smoke => "smoke",
            Self::Quick => "quick",
            Self::Full => "full",
            Self::Exhaustive => "exhaustive",
            Self::Soak => "soak",
        }
    }
}

#[derive(Debug, Clone)]
struct StepCmd {
    label: String,
    program: String,
    args: Vec<String>,
}

fn print_help() {
    println!("DovetailDB Unified Benchmark & Regression CLI (dovetail-bench)");
    println!();
    println!("USAGE:");
    println!("  dovetail-bench [OPTIONS]");
    println!();
    println!("PROFILES:");
    println!("  --profile <smoke|quick|full|exhaustive|soak>  Execution profile (default: quick)");
    println!("  --duration <30m|2h|8h|24h|48h|Ns>             Soak duration (for --profile soak)");
    println!("  --soak-workload <fixed|growing>               Soak dataset mode (default: fixed)");
    println!();
    println!("SELECTION:");
    println!("  --affected                                    Smart regression selection from git diff");
    println!("  --base <REV>                                  Git base ref for --affected (default: HEAD)");
    println!("  --suite <embedded|ffi|pgwire|sqlite|postgres|scaling>");
    println!("  --scenario <ID>                               Specific scenario ID (1..53); repeatable");
    println!();
    println!("OPTIONS:");
    println!("  --pg-addr <HOST:PORT>                         Reference PostgreSQL 18 address");
    println!("  --pg-user <USER>                              Reference PostgreSQL user (default: postgres)");
    println!("  --pg-pass <PASS>                              Reference PostgreSQL password");
    println!("  --pg-db <DB>                                  Reference PostgreSQL db (default: postgres)");
    println!("  --out-dir <PATH>                              Artifact/telemetry output directory");
    println!("  --debug                                       Use debug profile instead of --release");
    println!("  --dry-run                                     Print resolved plan without running");
    println!("  -h, --help                                    Show this help");
}

fn parse_duration_secs(s: &str) -> Result<u64, String> {
    let lower = s.trim().to_ascii_lowercase();
    if let Some(h) = lower.strip_suffix('h') {
        let v: u64 = h.parse().map_err(|_| format!("Invalid hours: {}", s))?;
        Ok(v.saturating_mul(3600))
    } else if let Some(m) = lower.strip_suffix('m') {
        let v: u64 = m.parse().map_err(|_| format!("Invalid minutes: {}", s))?;
        Ok(v.saturating_mul(60))
    } else if let Some(sec) = lower.strip_suffix('s') {
        sec.parse::<u64>().map_err(|_| format!("Invalid seconds: {}", s))
    } else {
        lower.parse::<u64>().map_err(|_| format!("Invalid duration: {}", s))
    }
}

/// Inspects `git diff` + staged + untracked files and maps changed modules to targeted regression suites (§5).
fn detect_changed_files(base_ref: Option<&str>) -> Vec<String> {
    let mut files = BTreeSet::new();
    let queries: Vec<Vec<&str>> = if let Some(base) = base_ref {
        vec![
            vec!["diff", "--name-only", base],
            vec!["status", "--porcelain"],
        ]
    } else {
        vec![
            vec!["diff", "--name-only", "HEAD"],
            vec!["diff", "--name-only", "--cached"],
            vec!["ls-files", "--others", "--exclude-standard"],
        ]
    };

    for q in queries {
        if let Ok(out) = Command::new("git").args(&q).output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                for line in s.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let path = if q[0] == "status" && trimmed.len() > 3 {
                        trimmed[3..].trim()
                    } else {
                        trimmed
                    };
                    if !path.is_empty() {
                        files.insert(path.replace('\\', "/"));
                    }
                }
            }
        }
    }
    files.into_iter().collect()
}

#[derive(Debug, Default)]
struct AffectedPlan {
    categories: BTreeSet<&'static str>,
    cargo_tests: Vec<(String, Vec<String>)>,
    pgwire_scenarios: BTreeSet<u32>,
    embedded_suites: BTreeSet<&'static str>,
}

fn build_affected_plan(changed: &[String]) -> AffectedPlan {
    let mut plan = AffectedPlan::default();

    // Always retain core correctness checks regardless of diff (§5).
    plan.categories.insert("core_correctness");

    for path in changed {
        let p = path.to_ascii_lowercase();
        if !(p.starts_with("crates/") || p.starts_with("cli/") || p == "cargo.toml" || p.ends_with("/cargo.toml")) {
            continue;
        }
        if p.contains("dovetail-pgwire") || p.contains("wire.rs") || p.contains("session.rs") {
            plan.categories.insert("pgwire_protocol");
            for id in [33, 35, 36, 37, 38, 44, 45, 46, 52, 53] {
                plan.pgwire_scenarios.insert(id);
            }
        }
        if p.contains("dovetail-txn")
            || p.contains("txn")
            || p.contains("version_store")
            || p.contains("lock_manager")
        {
            plan.categories.insert("txn_mvcc_concurrency");
            for id in [40, 41, 44, 45] {
                plan.pgwire_scenarios.insert(id);
            }
            plan.embedded_suites.insert("stress");
        }
        if p.contains("dovetail-wal")
            || p.contains("wal")
            || p.contains("checkpoint")
            || p.contains("doublewrite")
        {
            plan.categories.insert("wal_durability_recovery");
            for id in [40, 44, 51] {
                plan.pgwire_scenarios.insert(id);
            }
            plan.embedded_suites.insert("stress");
            plan.embedded_suites.insert("p0");
        }
        if p.contains("buffer_pool") || p.contains("pager") || p.contains("main.rs") {
            plan.categories.insert("buffer_pool_memory");
            for id in [31, 49, 50] {
                plan.pgwire_scenarios.insert(id);
            }
            plan.embedded_suites.insert("scale");
        }
        if p.contains("dovetail-sql") || p.contains("parser") || p.contains("/exec/") {
            plan.categories.insert("sql_parser_executor");
            for id in [35, 36, 45, 49, 50, 52] {
                plan.pgwire_scenarios.insert(id);
            }
            plan.embedded_suites.insert("core");
            plan.embedded_suites.insert("p1");
        }
        if p.contains("gin") || p.contains("fts") || p.contains("json_index") || p.contains("dovetail-json") {
            plan.categories.insert("gin_fts_indexes");
            plan.embedded_suites.insert("core");
            plan.embedded_suites.insert("p1");
        }
        if p.contains("dovetail-ffi") {
            plan.categories.insert("c_abi_ffi");
            plan.embedded_suites.insert("core");
        }
        if p.contains("dovetail-common")
            || p.contains("dovetail-storage")
            || p.ends_with("dovetail-db/src/lib.rs")
            || p.ends_with("cargo.toml")
        {
            // Shared infrastructure change -> broaden scope (§5)
            plan.categories.insert("shared_infra_broad");
            for id in [34, 35, 39, 40, 41, 44, 45, 46, 49, 50, 51, 52] {
                plan.pgwire_scenarios.insert(id);
            }
            plan.embedded_suites.insert("core");
            plan.embedded_suites.insert("stress");
        }
    }

    // Core correctness regression tests ALWAYS included
    plan.cargo_tests.push((
        "Core correctness (PK uniqueness + concurrent write atomicity + timestamp)".into(),
        vec![
            "-p".into(),
            "dovetail-db".into(),
            "--test".into(),
            "concurrent_write_atomicity".into(),
            "--test".into(),
            "pk_uniqueness".into(),
            "--test".into(),
            "timestamp_parsing".into(),
        ],
    ));
    plan.cargo_tests.push((
        "PG Wire protocol + metadata persistence + differential".into(),
        vec![
            "-p".into(),
            "dovetail-pgwire".into(),
            "--test".into(),
            "metadata_persistence".into(),
            "--test".into(),
            "pg_differential".into(),
        ],
    ));

    if plan.categories.contains("txn_mvcc_concurrency")
        || plan.categories.contains("shared_infra_broad")
    {
        plan.cargo_tests.push((
            "dovetail-txn unit suite".into(),
            vec!["-p".into(), "dovetail-txn".into()],
        ));
    }
    if plan.categories.contains("wal_durability_recovery")
        || plan.categories.contains("shared_infra_broad")
    {
        plan.cargo_tests.push((
            "dovetail-wal + crash_fuzz_and_security".into(),
            vec!["-p".into(), "dovetail-wal".into()],
        ));
        plan.cargo_tests.push((
            "dovetail-db crash_fuzz_and_security".into(),
            vec![
                "-p".into(),
                "dovetail-db".into(),
                "--test".into(),
                "crash_fuzz_and_security".into(),
            ],
        ));
    }
    if plan.categories.contains("buffer_pool_memory")
        || plan.categories.contains("shared_infra_broad")
    {
        plan.cargo_tests.push((
            "dovetail-storage + streaming_and_eviction".into(),
            vec!["-p".into(), "dovetail-storage".into()],
        ));
        plan.cargo_tests.push((
            "dovetail-db streaming_and_eviction".into(),
            vec![
                "-p".into(),
                "dovetail-db".into(),
                "--test".into(),
                "streaming_and_eviction".into(),
            ],
        ));
    }
    if plan.categories.contains("sql_parser_executor")
        || plan.categories.contains("gin_fts_indexes")
        || plan.categories.contains("shared_infra_broad")
    {
        plan.cargo_tests.push((
            "dovetail-sql + dovetail-json + dovetail-db lib".into(),
            vec!["-p".into(), "dovetail-sql".into(), "-p".into(), "dovetail-json".into()],
        ));
        plan.cargo_tests.push((
            "dovetail-db lib + nulls_order_and_correctness".into(),
            vec![
                "-p".into(),
                "dovetail-db".into(),
                "--lib".into(),
                "--test".into(),
                "nulls_order_and_correctness".into(),
            ],
        ));
    }
    if plan.categories.contains("c_abi_ffi") || plan.categories.contains("shared_infra_broad") {
        plan.cargo_tests.push((
            "dovetail-ffi C-ABI unit suite".into(),
            vec!["-p".into(), "dovetail-ffi".into()],
        ));
    }

    plan
}

/// Built-in fast (<2s) native embedded + PG Wire smoke check covering every §4 SMOKE requirement.
fn run_builtin_smoke_check() -> Result<(), String> {
    let t0 = Instant::now();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!("dt_bench_smoke_{}.dtdb", ts));
    let cleanup = |p: &PathBuf| {
        let _ = std::fs::remove_file(p);
        let _ = std::fs::remove_file(format!("{}.dtwal", p.display()));
        let _ = std::fs::remove_file(format!("{}.dtdwb", p.display()));
        let _ = std::fs::remove_file(format!("{}.lock", p.display()));
    };
    cleanup(&db_path);

    // 1. Native Embedded CRUD, Prepared Statements, Txn Commit/Rollback, Duplicate PK, MVCC
    {
        let db = Arc::new(
            Database::open(&db_path, DatabaseOptions::default())
                .map_err(|e| format!("open failed: {}", e))?,
        );
        db.execute_sql(
            "CREATE TABLE smoke_t (id INT4 PRIMARY KEY, name TEXT NOT NULL, val BIGINT NOT NULL)",
        )
        .map_err(|e| format!("create table: {}", e))?;

        let ins = db
            .prepare("INSERT INTO smoke_t VALUES ($1, $2, $3)")
            .map_err(|e| format!("prepare insert: {}", e))?;
        db.execute_prepared(&ins, &[Value::Int64(1), Value::Text("Türkçe-α".into()), Value::Int64(100)])
            .map_err(|e| format!("exec insert: {}", e))?;

        // Duplicate PK must fail cleanly and preserve existing row
        let dup = db.execute_sql("INSERT INTO smoke_t VALUES (1, 'overwrite', 999)");
        if dup.is_ok() {
            cleanup(&db_path);
            return Err("Duplicate PK INSERT unexpectedly succeeded!".into());
        }

        // MVCC snapshot isolation + rollback check
        let mut c1 = Connection::new(db.clone());
        let mut c2 = Connection::new(db.clone());
        c1.execute_sql("BEGIN").map_err(|e| e.to_string())?;
        let snap_before = c1.execute_sql("SELECT val FROM smoke_t WHERE id = 1").map_err(|e| e.to_string())?;
        assert_eq!(snap_before.rows[0][0], Value::Int64(100));

        c2.execute_sql("BEGIN").map_err(|e| e.to_string())?;
        c2.execute_sql("UPDATE smoke_t SET val = 250 WHERE id = 1").map_err(|e| e.to_string())?;
        c2.execute_sql("ROLLBACK").map_err(|e| e.to_string())?;

        c2.execute_sql("UPDATE smoke_t SET val = 175 WHERE id = 1").map_err(|e| e.to_string())?;
        let snap_still = c1.execute_sql("SELECT val FROM smoke_t WHERE id = 1").map_err(|e| e.to_string())?;
        if snap_still.rows[0][0] != Value::Int64(100) {
            cleanup(&db_path);
            return Err(format!("MVCC snapshot violation: got {:?}", snap_still.rows[0][0]));
        }
        c1.execute_sql("COMMIT").map_err(|e| e.to_string())?;

        // PG Wire startup + SQLSTATE 23505 check on live server
        let srv = PgWireServer::bind(
            db.clone(),
            PgServerConfig {
                host: "127.0.0.1".into(),
                port: 0,
                ..PgServerConfig::default()
            },
        )
        .map_err(|e| format!("pgwire bind: {}", e))?;
        let addr = srv.local_addr().map_err(|e| e.to_string())?;
        let mut handle = srv.spawn_background().map_err(|e| e.to_string())?;

        let mut stream = TcpStream::connect(addr).map_err(|e| e.to_string())?;
        let mut payload = Vec::new();
        payload.extend_from_slice(&196608i32.to_be_bytes());
        payload.extend_from_slice(b"user\0postgres\0database\0dovetail\0\0");
        stream.write_all(&((payload.len() + 4) as i32).to_be_bytes()).map_err(|e| e.to_string())?;
        stream.write_all(&payload).map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;

        let read_until_z = |st: &mut TcpStream| -> Result<Option<String>, String> {
            let mut sqlstate = None;
            loop {
                let mut hdr = [0u8; 5];
                st.read_exact(&mut hdr).map_err(|e| e.to_string())?;
                let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                let mut body = vec![0u8; len - 4];
                if !body.is_empty() {
                    st.read_exact(&mut body).map_err(|e| e.to_string())?;
                }
                if hdr[0] == b'E' {
                    let mut p = 0usize;
                    while p < body.len() && body[p] != 0 {
                        let code = body[p];
                        p += 1;
                        let end = body[p..].iter().position(|&b| b == 0).unwrap_or(0) + p;
                        if code == b'C' {
                            sqlstate = Some(String::from_utf8_lossy(&body[p..end]).into_owned());
                        }
                        p = end + 1;
                    }
                }
                if hdr[0] == b'Z' {
                    return Ok(sqlstate);
                }
            }
        };
        let _ = read_until_z(&mut stream)?;

        let dup_sql = "INSERT INTO smoke_t VALUES (1, 'dup', 5);";
        let mut qmsg = Vec::with_capacity(dup_sql.len() + 6);
        qmsg.push(b'Q');
        qmsg.extend_from_slice(&((dup_sql.len() + 5) as i32).to_be_bytes());
        qmsg.extend_from_slice(dup_sql.as_bytes());
        qmsg.push(0);
        stream.write_all(&qmsg).map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        let state = read_until_z(&mut stream)?;
        if state.as_deref() != Some("23505") {
            cleanup(&db_path);
            return Err(format!("Expected PG Wire SQLSTATE 23505, got {:?}", state));
        }
        let _ = stream.write_all(&[b'X', 0, 0, 0, 4]);
        handle.stop();
        db.checkpoint().map_err(|e| format!("checkpoint: {}", e))?;
    }

    // 2. Reopen + deep integrity_check + verify exact state
    {
        let db = Database::open(&db_path, DatabaseOptions::default())
            .map_err(|e| format!("reopen failed: {}", e))?;
        let ic = db.execute_sql("PRAGMA integrity_check").map_err(|e| e.to_string())?;
        let ok = ic
            .rows
            .first()
            .and_then(|r| r.first())
            .map(|v| matches!(v, Value::Text(s) if s.eq_ignore_ascii_case("ok")))
            .unwrap_or(false);
        if !ok {
            cleanup(&db_path);
            return Err(format!("integrity_check failed: {:?}", ic.rows));
        }
        let r = db
            .execute_sql("SELECT name, val FROM smoke_t WHERE id = 1")
            .map_err(|e| e.to_string())?;
        if r.rows.len() != 1 || r.rows[0][0] != Value::Text("Türkçe-α".into()) || r.rows[0][1] != Value::Int64(175) {
            cleanup(&db_path);
            return Err(format!("Post-reopen state mismatch: {:?}", r.rows));
        }
    }

    cleanup(&db_path);
    println!(
        "[SMOKE BUILTIN] PASS ({:.1} ms) — CRUD, Prepared, DupPK 23505, MVCC, Rollback, PG Wire, Reopen, integrity_check",
        t0.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}

fn execute_steps(steps: &[StepCmd], dry_run: bool) -> Result<(), String> {
    for (idx, step) in steps.iter().enumerate() {
        println!(
            "\n[{}/{}] {} -> {} {}",
            idx + 1,
            steps.len(),
            step.label,
            step.program,
            step.args.join(" ")
        );
        if dry_run {
            continue;
        }
        let t0 = Instant::now();
        let mut cmd = Command::new(&step.program);
        cmd.args(&step.args);
        // On Windows, `cargo test -p dovetail-pgwire` rebuilds binaries in the shared target dir
        // and fails with `Access is denied (os error 5)` when trying to overwrite the currently
        // running `dovetail-bench.exe`. Isolate cargo test outputs in a cached sibling dir!
        if cfg!(windows)
            && step.program == "cargo"
            && step.args.first().map(|s| s.as_str()) == Some("test")
            && std::env::var_os("CARGO_TARGET_DIR").is_none()
        {
            cmd.env("CARGO_TARGET_DIR", "target/bench-tests");
        }
        let status = cmd
            .status()
            .map_err(|e| format!("Failed to spawn '{}': {}", step.program, e))?;
        if !status.success() {
            return Err(format!(
                "Step '{}' failed with status {} after {:.1}s",
                step.label,
                status,
                t0.elapsed().as_secs_f64()
            ));
        }
        println!(
            "[PASS] {} ({:.1}s)",
            step.label,
            t0.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return;
    }

    let mut profile = BenchProfile::Quick;
    let mut profile_explicit = false;
    let mut duration_secs: Option<u64> = None;
    let mut soak_workload = "fixed".to_string();
    let mut affected = false;
    let mut base_ref: Option<String> = None;
    let mut suite: Option<String> = None;
    let mut scenarios: Vec<u32> = Vec::new();
    let mut pg_addr: Option<String> = None;
    let mut pg_user: Option<String> = None;
    let mut pg_pass: Option<String> = None;
    let mut pg_db: Option<String> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut release = true;
    let mut dry_run = false;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                i += 1;
                let Some(v) = args.get(i).and_then(|s| BenchProfile::parse(s)) else {
                    eprintln!("Invalid --profile (expected smoke|quick|full|exhaustive|soak)");
                    std::process::exit(1);
                };
                profile = v;
                profile_explicit = true;
            }
            "--duration" => {
                i += 1;
                let Some(s) = args.get(i) else {
                    eprintln!("Missing value for --duration");
                    std::process::exit(1);
                };
                match parse_duration_secs(s) {
                    Ok(secs) => duration_secs = Some(secs),
                    Err(e) => {
                        eprintln!("{}", e);
                        std::process::exit(1);
                    }
                }
            }
            "--soak-workload" => {
                i += 1;
                if let Some(s) = args.get(i) {
                    soak_workload = s.to_ascii_lowercase();
                }
            }
            "--affected" => affected = true,
            "--base" => {
                i += 1;
                base_ref = args.get(i).cloned();
            }
            "--suite" => {
                i += 1;
                suite = args.get(i).map(|s| s.to_ascii_lowercase());
            }
            "--scenario" => {
                i += 1;
                if let Some(id) = args.get(i).and_then(|s| s.parse::<u32>().ok()) {
                    scenarios.push(id);
                } else {
                    eprintln!("Invalid --scenario ID");
                    std::process::exit(1);
                }
            }
            "--pg-addr" => {
                i += 1;
                pg_addr = args.get(i).cloned();
            }
            "--pg-user" => {
                i += 1;
                pg_user = args.get(i).cloned();
            }
            "--pg-pass" => {
                i += 1;
                pg_pass = args.get(i).cloned();
            }
            "--pg-db" => {
                i += 1;
                pg_db = args.get(i).cloned();
            }
            "--out-dir" => {
                i += 1;
                out_dir = args.get(i).map(PathBuf::from);
            }
            "--debug" => release = false,
            "--release" => release = true,
            "--dry-run" => dry_run = true,
            other => {
                eprintln!("Unknown argument: {}", other);
                std::process::exit(1);
            }
        }
        i += 1;
    }

    let build_flag: Vec<String> = if release { vec!["--release".into()] } else { Vec::new() };
    let mut pg_flags: Vec<String> = Vec::new();
    if let Some(ref a) = pg_addr {
        pg_flags.extend(["--pg-addr".into(), a.clone()]);
    }
    if let Some(ref u) = pg_user {
        pg_flags.extend(["--pg-user".into(), u.clone()]);
    }
    if let Some(ref p) = pg_pass {
        pg_flags.extend(["--pg-pass".into(), p.clone()]);
    }
    if let Some(ref d) = pg_db {
        pg_flags.extend(["--pg-db".into(), d.clone()]);
    }
    if let Some(ref od) = out_dir {
        let _ = std::fs::create_dir_all(od);
        pg_flags.extend(["--telemetry-dir".into(), od.display().to_string()]);
    }

    println!(
        "=== dovetail-bench | os={}-{} | profile={} | release={} | dry_run={} ===",
        std::env::consts::OS,
        std::env::consts::ARCH,
        profile.as_str(),
        release,
        dry_run
    );

    let mut steps: Vec<StepCmd> = Vec::new();

    // 1. Specific --scenario selection
    if !scenarios.is_empty() {
        let mut pg_ids = Vec::new();
        let mut emb_ids = Vec::new();
        for &id in &scenarios {
            if suite.as_deref() == Some("embedded") || suite.as_deref() == Some("sqlite") {
                emb_ids.push(id);
            } else if suite.as_deref() == Some("pgwire") || id >= 29 {
                pg_ids.push(id);
            } else {
                emb_ids.push(id);
            }
        }
        if !emb_ids.is_empty() {
            let mut a = vec!["run".into()];
            a.extend(build_flag.clone());
            a.extend(["-p".into(), "dovetail-db".into(), "--example".into(), "bench_harness".into(), "--".into()]);
            a.extend(["--suite".into(), "core".into()]);
            steps.push(StepCmd {
                label: format!("Embedded scenarios {:?}", emb_ids),
                program: "cargo".into(),
                args: a,
            });
        }
        if !pg_ids.is_empty() {
            let mut b = vec!["build".into()];
            b.extend(build_flag.clone());
            b.extend(["-p".into(), "dovetail-pgwire".into(), "--bin".into(), "dovetail-pgwire".into()]);
            steps.push(StepCmd {
                label: "Build dovetail-pgwire server".into(),
                program: "cargo".into(),
                args: b,
            });

            let mut a = vec!["run".into()];
            a.extend(build_flag.clone());
            a.extend(["-p".into(), "dovetail-pgwire".into(), "--example".into(), "pgwire_bench".into(), "--".into()]);
            a.extend(["--profile".into(), if profile == BenchProfile::Full { "full".into() } else { "quick".into() }]);
            for id in &pg_ids {
                a.extend(["--scenario".into(), id.to_string()]);
            }
            a.extend(pg_flags.clone());
            steps.push(StepCmd {
                label: format!("PG Wire scenarios {:?}", pg_ids),
                program: "cargo".into(),
                args: a,
            });
        }
    } else if affected {
        // 2. Smart git-diff regression selection (§5)
        let changed = detect_changed_files(base_ref.as_deref());
        let plan = build_affected_plan(&changed);
        println!(
            "Smart selection (--affected): {} changed files -> categories: {:?}",
            changed.len(),
            plan.categories
        );
        for (lbl, extra) in plan.cargo_tests {
            let mut a = vec!["test".into()];
            a.extend(build_flag.clone());
            a.extend(extra);
            steps.push(StepCmd {
                label: lbl,
                program: "cargo".into(),
                args: a,
            });
        }
        if !plan.embedded_suites.is_empty() {
            for s in plan.embedded_suites {
                let mut a = vec!["run".into()];
                a.extend(build_flag.clone());
                a.extend([
                    "-p".into(),
                    "dovetail-db".into(),
                    "--example".into(),
                    "bench_harness".into(),
                    "--".into(),
                    "--suite".into(),
                    s.into(),
                ]);
                steps.push(StepCmd {
                    label: format!("Embedded suite '{}'", s),
                    program: "cargo".into(),
                    args: a,
                });
            }
        }
        if !plan.pgwire_scenarios.is_empty() {
            let mut b = vec!["build".into()];
            b.extend(build_flag.clone());
            b.extend(["-p".into(), "dovetail-pgwire".into(), "--bin".into(), "dovetail-pgwire".into()]);
            steps.push(StepCmd {
                label: "Build dovetail-pgwire server".into(),
                program: "cargo".into(),
                args: b,
            });
            let mut a = vec!["run".into()];
            a.extend(build_flag.clone());
            a.extend([
                "-p".into(),
                "dovetail-pgwire".into(),
                "--example".into(),
                "pgwire_bench".into(),
                "--".into(),
                "--profile".into(),
                "quick".into(),
            ]);
            for id in &plan.pgwire_scenarios {
                a.extend(["--scenario".into(), id.to_string()]);
            }
            a.extend(pg_flags.clone());
            steps.push(StepCmd {
                label: format!("Affected PG Wire scenarios {:?}", plan.pgwire_scenarios),
                program: "cargo".into(),
                args: a,
            });
        }
    } else if let Some(ref s) = suite {
        // 3. Explicit --suite routing
        match s.as_str() {
            "embedded" | "sqlite" => {
                let mut a = vec!["run".into()];
                a.extend(build_flag.clone());
                a.extend([
                    "-p".into(),
                    "dovetail-db".into(),
                    "--example".into(),
                    "bench_harness".into(),
                    "--".into(),
                    "--suite".into(),
                    if profile == BenchProfile::Quick { "core".into() } else { "all".into() },
                ]);
                steps.push(StepCmd {
                    label: format!("Embedded vs SQLite suite ({})", profile.as_str()),
                    program: "cargo".into(),
                    args: a,
                });
            }
            "ffi" => {
                let mut b = vec!["build".into()];
                b.extend(build_flag.clone());
                b.extend(["-p".into(), "dovetail-ffi".into()]);
                steps.push(StepCmd {
                    label: "Build production dovetail-ffi C-ABI library".into(),
                    program: "cargo".into(),
                    args: b,
                });
                let mut t = vec!["test".into()];
                t.extend(build_flag.clone());
                t.extend(["-p".into(), "dovetail-ffi".into()]);
                steps.push(StepCmd {
                    label: "Run dovetail-ffi C-ABI test suite".into(),
                    program: "cargo".into(),
                    args: t,
                });
            }
            "pgwire" | "postgres" => {
                let mut b = vec!["build".into()];
                b.extend(build_flag.clone());
                b.extend(["-p".into(), "dovetail-pgwire".into(), "--bin".into(), "dovetail-pgwire".into()]);
                steps.push(StepCmd {
                    label: "Build dovetail-pgwire server".into(),
                    program: "cargo".into(),
                    args: b,
                });
                let mut a = vec!["run".into()];
                a.extend(build_flag.clone());
                a.extend([
                    "-p".into(),
                    "dovetail-pgwire".into(),
                    "--example".into(),
                    "pgwire_bench".into(),
                    "--".into(),
                    "--profile".into(),
                    if profile == BenchProfile::Full || profile == BenchProfile::Exhaustive {
                        "full".into()
                    } else {
                        "quick".into()
                    },
                ]);
                if s == "postgres" {
                    a.extend(["--scenario".into(), "52".into()]);
                }
                a.extend(pg_flags.clone());
                steps.push(StepCmd {
                    label: format!("PG Wire / PostgreSQL suite ({})", s),
                    program: "cargo".into(),
                    args: a,
                });
            }
            "scaling" => {
                println!("NOTE: Multi-vCPU scaling suite requires cloud VM resize orchestrator (4/8/16 vCPU).");
                println!("Running local single-host scaling baseline (scenarios #39, #40, #41)...");
                let mut a = vec!["run".into()];
                a.extend(build_flag.clone());
                a.extend([
                    "-p".into(),
                    "dovetail-pgwire".into(),
                    "--example".into(),
                    "pgwire_bench".into(),
                    "--".into(),
                    "--profile".into(),
                    "quick".into(),
                    "--scenario".into(),
                    "39".into(),
                    "--scenario".into(),
                    "40".into(),
                    "--scenario".into(),
                    "41".into(),
                ]);
                a.extend(pg_flags.clone());
                steps.push(StepCmd {
                    label: "Concurrency scaling baseline (#39, #40, #41)".into(),
                    program: "cargo".into(),
                    args: a,
                });
            }
            other => {
                eprintln!(
                    "Unknown --suite '{}' (expected embedded|ffi|pgwire|sqlite|postgres|scaling)",
                    other
                );
                std::process::exit(1);
            }
        }
    } else {
        // 4. Profile execution (§4)
        match profile {
            BenchProfile::Smoke => {
                if !dry_run {
                    if let Err(e) = run_builtin_smoke_check() {
                        eprintln!("[SMOKE BUILTIN] FAIL: {}", e);
                        std::process::exit(1);
                    }
                } else {
                    println!("[0/N] Built-in smoke check (CRUD, Prepared, DupPK 23505, MVCC, PG Wire, Reopen, integrity_check)");
                }
                let mut a = vec!["test".into()];
                a.extend(build_flag.clone());
                a.extend([
                    "-p".into(),
                    "dovetail-db".into(),
                    "--test".into(),
                    "concurrent_write_atomicity".into(),
                    "--test".into(),
                    "pk_uniqueness".into(),
                    "--test".into(),
                    "timestamp_parsing".into(),
                ]);
                steps.push(StepCmd {
                    label: "Smoke correctness tests (lost update + PK + timestamp)".into(),
                    program: "cargo".into(),
                    args: a,
                });
                let mut b = vec!["test".into()];
                b.extend(build_flag.clone());
                b.extend(["-p".into(), "dovetail-ffi".into()]);
                steps.push(StepCmd {
                    label: "Smoke C-ABI FFI test".into(),
                    program: "cargo".into(),
                    args: b,
                });
                let mut c = vec!["test".into()];
                c.extend(build_flag.clone());
                c.extend([
                    "-p".into(),
                    "dovetail-pgwire".into(),
                    "--test".into(),
                    "metadata_persistence".into(),
                    "--test".into(),
                    "pg_differential".into(),
                ]);
                steps.push(StepCmd {
                    label: "Smoke PG Wire metadata + differential tests".into(),
                    program: "cargo".into(),
                    args: c,
                });
            }
            BenchProfile::Quick => {
                let mut t = vec!["test".into()];
                t.extend(build_flag.clone());
                t.extend([
                    "-p".into(),
                    "dovetail-db".into(),
                    "--test".into(),
                    "concurrent_write_atomicity".into(),
                    "--test".into(),
                    "pk_uniqueness".into(),
                    "--test".into(),
                    "timestamp_parsing".into(),
                ]);
                steps.push(StepCmd {
                    label: "Quick correctness gate".into(),
                    program: "cargo".into(),
                    args: t,
                });
                let mut b = vec!["build".into()];
                b.extend(build_flag.clone());
                b.extend(["-p".into(), "dovetail-pgwire".into(), "--bin".into(), "dovetail-pgwire".into()]);
                steps.push(StepCmd {
                    label: "Build dovetail-pgwire server".into(),
                    program: "cargo".into(),
                    args: b,
                });
                let mut e = vec!["run".into()];
                e.extend(build_flag.clone());
                e.extend([
                    "-p".into(),
                    "dovetail-db".into(),
                    "--example".into(),
                    "bench_harness".into(),
                    "--".into(),
                    "--suite".into(),
                    "core".into(),
                ]);
                steps.push(StepCmd {
                    label: "Quick embedded core benchmarks".into(),
                    program: "cargo".into(),
                    args: e,
                });
                let mut p = vec!["run".into()];
                p.extend(build_flag.clone());
                p.extend([
                    "-p".into(),
                    "dovetail-pgwire".into(),
                    "--example".into(),
                    "pgwire_bench".into(),
                    "--".into(),
                    "--profile".into(),
                    "quick".into(),
                ]);
                p.extend(pg_flags.clone());
                steps.push(StepCmd {
                    label: "Quick PG Wire suite (#29-#53, #32 isolated last)".into(),
                    program: "cargo".into(),
                    args: p,
                });
            }
            BenchProfile::Full | BenchProfile::Exhaustive => {
                let mut w = vec!["test".into()];
                w.extend(build_flag.clone());
                w.push("--workspace".into());
                steps.push(StepCmd {
                    label: "Full workspace correctness & FFI suite".into(),
                    program: "cargo".into(),
                    args: w,
                });
                let mut b = vec!["build".into()];
                b.extend(build_flag.clone());
                b.extend(["-p".into(), "dovetail-pgwire".into(), "--bin".into(), "dovetail-pgwire".into()]);
                steps.push(StepCmd {
                    label: "Build dovetail-pgwire server".into(),
                    program: "cargo".into(),
                    args: b,
                });
                let mut e = vec!["run".into()];
                e.extend(build_flag.clone());
                e.extend([
                    "-p".into(),
                    "dovetail-db".into(),
                    "--example".into(),
                    "bench_harness".into(),
                    "--".into(),
                    "--suite".into(),
                    "all".into(),
                ]);
                steps.push(StepCmd {
                    label: "Full embedded vs SQLite 30-scenario suite".into(),
                    program: "cargo".into(),
                    args: e,
                });
                let mut p = vec!["run".into()];
                p.extend(build_flag.clone());
                p.extend([
                    "-p".into(),
                    "dovetail-pgwire".into(),
                    "--example".into(),
                    "pgwire_bench".into(),
                    "--".into(),
                    "--profile".into(),
                    "full".into(),
                ]);
                if profile == BenchProfile::Exhaustive {
                    p.extend([
                        "--cancel-reps".into(),
                        "10000".into(),
                        "--ckpt-overlaps".into(),
                        "1000".into(),
                    ]);
                }
                p.extend(pg_flags.clone());
                steps.push(StepCmd {
                    label: format!("{} PG Wire suite (#29-#53)", profile.as_str()),
                    program: "cargo".into(),
                    args: p,
                });
            }
            BenchProfile::Soak => {
                let secs = duration_secs.unwrap_or(1_800);
                let mut b = vec!["build".into()];
                b.extend(build_flag.clone());
                b.extend(["-p".into(), "dovetail-pgwire".into(), "--bin".into(), "dovetail-pgwire".into()]);
                steps.push(StepCmd {
                    label: "Build dovetail-pgwire server".into(),
                    program: "cargo".into(),
                    args: b,
                });
                let mut p = vec!["run".into()];
                p.extend(build_flag.clone());
                p.extend([
                    "-p".into(),
                    "dovetail-pgwire".into(),
                    "--example".into(),
                    "pgwire_bench".into(),
                    "--".into(),
                    "--profile".into(),
                    "soak".into(),
                    "--scenario".into(),
                    "48".into(),
                    "--soak-secs".into(),
                    secs.to_string(),
                    "--soak-workload".into(),
                    soak_workload,
                ]);
                p.extend(pg_flags.clone());
                steps.push(StepCmd {
                    label: format!("Soak test ({}s)", secs),
                    program: "cargo".into(),
                    args: p,
                });
            }
        }
    }

    if !profile_explicit && !affected && suite.is_none() && scenarios.is_empty() {
        println!("(Defaulting to --profile quick; pass --help for all options)");
    }

    if let Err(e) = execute_steps(&steps, dry_run) {
        eprintln!("\nERROR: {}", e);
        std::process::exit(1);
    }
    println!("\n=== dovetail-bench COMPLETE ===");
}
