mod dovetail_ffi_loader;
mod platform;
mod sqlite_ffi;
mod suite_core;
mod suite_p0;
mod suite_p1;
mod suite_scale;
mod suite_stress;

use std::path::{Path, PathBuf};
use std::process::Command;

use platform::{
    cleanup_db, cpu_threads, iqr_f64, median_f64, mib_u64, mib_usize, os_label, WorkerResult,
};
use sqlite_ffi::SqliteApi;

#[derive(Clone, Copy)]
struct ScenarioDef {
    id: &'static str,
    suite: &'static str,
    title: &'static str,
    uses_shared_1m_db: bool,
}

const SCENARIOS: &[ScenarioDef] = &[
    // ---- Core Suite (Apples-to-Apples OLTP, C-ABI, Commit, JOIN, JSONB, FTS) ----
    ScenarioDef { id: "core_pk_read_10k", suite: "core", title: "10K Prepared SQL PK Reads", uses_shared_1m_db: false },
    ScenarioDef { id: "core_pk_read_10k_cabi", suite: "core", title: "10K PK Reads (C-ABI vs C-ABI)", uses_shared_1m_db: false },
    ScenarioDef { id: "core_insert_10k_txn", suite: "core", title: "10K SQL INSERT (1 Txn, FULL)", uses_shared_1m_db: false },
    ScenarioDef { id: "core_commit_1w", suite: "core", title: "Durable Commit 1W x 400 (FULL)", uses_shared_1m_db: false },
    ScenarioDef { id: "core_commit_8w", suite: "core", title: "Durable Commit 8W x 50 (FULL)", uses_shared_1m_db: false },
    ScenarioDef { id: "core_commit_8w_appmutex", suite: "core", title: "Durable Commit 8W (SQ AppMutex)", uses_shared_1m_db: false },
    ScenarioDef { id: "core_join_3table", suite: "core", title: "3-Table Star JOIN + GROUP BY", uses_shared_1m_db: false },
    ScenarioDef { id: "core_jsonb_50k", suite: "core", title: "50K JSONB Load + @> Filter", uses_shared_1m_db: false },
    ScenarioDef { id: "core_fts_50k", suite: "core", title: "50K FTS Index Build + Top-20", uses_shared_1m_db: false },

    // ---- Scale Suite (1,000,000 Rows Out-of-Core Paged Storage & Memory) ----
    ScenarioDef { id: "scale_1m_insert", suite: "scale", title: "1M SQL INSERT (4096/txn)+ckpt", uses_shared_1m_db: true },
    ScenarioDef { id: "scale_1m_select_64m", suite: "scale", title: "1M SQL SELECT * (5 col, 64M)", uses_shared_1m_db: true },
    ScenarioDef { id: "scale_1m_select_16m", suite: "scale", title: "1M SQL SELECT * (5 col, 16M)", uses_shared_1m_db: true },
    ScenarioDef { id: "scale_1m_agg_groupby", suite: "scale", title: "1M SQL COUNT+SUM & GROUP BY", uses_shared_1m_db: true },
    ScenarioDef { id: "scale_1m_topk_orderby", suite: "scale", title: "1M SQL ORDER BY DESC LIMIT 20", uses_shared_1m_db: true },
    ScenarioDef { id: "scale_1m_limit10", suite: "scale", title: "1M SQL SELECT * LIMIT 10", uses_shared_1m_db: true },

    // ---- Stress Suite (Random Splits, Churn/Vacuum, Mixed 8R+4W, GC, Indexes, Recovery, Overflow) ----
    ScenarioDef { id: "stress_random_pk_250k", suite: "stress", title: "250K Shuffled PK (16M) + Zipf", uses_shared_1m_db: false },
    ScenarioDef { id: "stress_churn_vacuum", suite: "stress", title: "Churn 100K->Upd/Del->VACUUM", uses_shared_1m_db: false },
    ScenarioDef { id: "stress_ycsb_mixed_8r4w", suite: "stress", title: "YCSB Mixed 8R+4W (WAL+FULL)", uses_shared_1m_db: false },
    ScenarioDef { id: "stress_long_snapshot_gc", suite: "stress", title: "Long Snapshot + 20K Hot Upd", uses_shared_1m_db: false },
    ScenarioDef { id: "stress_secondary_idx_100k", suite: "stress", title: "2x Secondary Idx 100K + Range", uses_shared_1m_db: false },
    ScenarioDef { id: "stress_wal_recovery", suite: "stress", title: "100K Uncheckpointed WAL Replay", uses_shared_1m_db: false },
    ScenarioDef { id: "stress_overflow_blobs", suite: "stress", title: "500x64KiB Overflow + VACUUM", uses_shared_1m_db: false },

    // ---- P0 Suite (Fault Injection, Contended OLTP, Huge Txn Rollback, Constraints/Cascade) ----
    ScenarioDef { id: "stress_fault_injection", suite: "p0", title: "OS Kill + Torn WAL/DWB Recovery", uses_shared_1m_db: false },
    ScenarioDef { id: "stress_contended_oltp", suite: "p0", title: "8W Hotspot Transfer (Conflicts)", uses_shared_1m_db: false },
    ScenarioDef { id: "stress_huge_txn_rollback", suite: "p0", title: "50MiB Single Txn RB+CMT (16M)", uses_shared_1m_db: false },
    ScenarioDef { id: "stress_constraints_cascade", suite: "p0", title: "FK CASCADE + UNIQUE+CHECK+TRIG", uses_shared_1m_db: false },

    // ---- P1 Suite (Large JOIN+Sort Spill, S3-FIFO Scan Resistance, Multi-Process Lock, AEAD Crypto) ----
    ScenarioDef { id: "p1_large_join_groupby_spill", suite: "p1", title: "300Kx50K JOIN+GB+Sort (16M)", uses_shared_1m_db: false },
    ScenarioDef { id: "p1_s3fifo_scan_resistance", suite: "p1", title: "S3-FIFO 128M Scan vs 8M Hot", uses_shared_1m_db: false },
    ScenarioDef { id: "p1_multiprocess_locking", suite: "p1", title: "Multi-Proc Lock + Kill Release", uses_shared_1m_db: false },
    ScenarioDef { id: "p1_encryption_aead", suite: "p1", title: "ChaCha20-Poly1305 AEAD vs Plain", uses_shared_1m_db: false },
    ScenarioDef { id: "p1_gin_fts_churn", suite: "p1", title: "GIN+FTS 15K->5K Upd->5K Del+VAC", uses_shared_1m_db: false },
    ScenarioDef { id: "p1_steady_state_openloop", suite: "p1", title: "Steady-State AutoCkpt Open-Loop", uses_shared_1m_db: false },
];

struct AggRow {
    def: ScenarioDef,
    dt_ms: f64,
    sq_ms: f64,
    dt_iqr: (f64, f64),
    sq_iqr: (f64, f64),
    dt_p99: f64,
    sq_p99: f64,
    dt_peak_mib: f64,
    sq_peak_mib: f64,
    dt_live_mib: f64,
    sq_live_mib: f64,
    dt_disk_mib: f64,
    sq_disk_mib: f64,
    dt_note: String,
    sq_note: String,
    dt_err: Option<String>,
    sq_err: Option<String>,
}

#[derive(Clone)]
struct HarnessConfig {
    sqlite_page_size: usize,
    sqlite_cache_mode: String,
    sqlite_writer_mode: String,
    p99_scale: usize,
    aa_noise: bool,
}

fn spawn_worker(
    exe: &Path,
    scenario: &str,
    engine: &str,
    db_path: &Path,
    cfg: &HarnessConfig,
) -> Result<WorkerResult, String> {
    let out = Command::new(exe)
        .arg("--worker")
        .arg(scenario)
        .arg(engine)
        .arg(db_path)
        .env("HARNESS_SQLITE_PAGE_SIZE", cfg.sqlite_page_size.to_string())
        .env("HARNESS_SQLITE_CACHE_MODE", &cfg.sqlite_cache_mode)
        .env("HARNESS_SQLITE_WRITER_MODE", &cfg.sqlite_writer_mode)
        .env("HARNESS_P99_SCALE", cfg.p99_scale.to_string())
        .output()
        .map_err(|e| format!("spawn error: {}", e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let summary = stderr
            .lines()
            .find(|l| l.contains("panicked at") || l.contains("Err value:") || l.contains("assertion"))
            .or_else(|| stderr.lines().find(|l| !l.trim().is_empty()))
            .unwrap_or("non-zero exit")
            .trim()
            .to_string();
        return Err(summary);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    WorkerResult::parse(&stdout).ok_or_else(|| "missing HARNESS_RESULT line".into())
}

fn run_worker_entry(scenario: &str, engine: &str, db_path: &Path) {
    let res = if scenario.starts_with("core_") {
        suite_core::run(scenario, engine, db_path)
    } else if scenario.starts_with("scale_") {
        suite_scale::run(scenario, engine, db_path)
    } else if matches!(
        scenario,
        "stress_fault_injection"
            | "stress_contended_oltp"
            | "stress_huge_txn_rollback"
            | "stress_constraints_cascade"
    ) {
        suite_p0::run(scenario, engine, db_path)
    } else if scenario.starts_with("p1_") {
        suite_p1::run(scenario, engine, db_path)
    } else if scenario.starts_with("stress_") {
        suite_stress::run(scenario, engine, db_path)
    } else {
        panic!("unknown scenario: {}", scenario);
    };
    res.emit(scenario, engine);
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn print_help() {
    println!("DovetailDB Standard Cross-Platform Benchmark Harness (Windows x64 & Linux x64)");
    println!("Usage: bench_harness [OPTIONS]");
    println!("  --suite <quick|core|scale|stress|p0|p1|all> Select suite (default: core)");
    println!("  --only <substring>                          Filter scenarios by id substring");
    println!("  --rounds <N>                                Alternating A/B rounds (default: 1 for all/stress, 3 for core)");
    println!("  --sqlite-page-size <4096|16384>             SQLite PRAGMA page_size (default: 4096)");
    println!("  --sqlite-cache-mode <equal-total|per-conn>  Multi-conn SQLite cache budget (default: equal-total)");
    println!("  --sqlite-writer-mode <busy-timeout|app-mutex> SQLite multi-writer coordination (default: busy-timeout)");
    println!("  --p99-scale <N>                             Multiply commit/YCSB txn counts by N for larger p99 samples (default: 1)");
    println!("  --aa-noise                                  A/A noise-floor calibration (DovetailDB vs DovetailDB)");
    println!("  --json <path>                               Write machine-readable JSON report");
    println!("  --md <path>                                 Write Markdown report");
    println!("  --list                                      List all scenarios and exit");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("--worker") {
        run_worker_entry(&args[2], &args[3], Path::new(&args[4]));
        return;
    }
    if args.get(1).map(|s| s.as_str()) == Some("--kill-target") {
        suite_p0::run_kill_target(&args[2], Path::new(&args[3]), Path::new(&args[4]));
        return;
    }
    if args.get(1).map(|s| s.as_str()) == Some("--lock-holder") {
        suite_p1::run_lock_holder(&args[2], Path::new(&args[3]));
        return;
    }

    let mut suite = "core".to_string();
    let mut only: Option<String> = None;
    let mut rounds: usize = 3;
    let mut rounds_explicit = false;
    let mut json_out: Option<PathBuf> = None;
    let mut md_out: Option<PathBuf> = None;
    let mut cfg = HarnessConfig {
        sqlite_page_size: 4096,
        sqlite_cache_mode: "equal-total".into(),
        sqlite_writer_mode: "busy-timeout".into(),
        p99_scale: 1,
        aa_noise: false,
    };

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return;
            }
            "--list" => {
                for s in SCENARIOS {
                    println!("{:<28} [{:<6}] {}", s.id, s.suite, s.title);
                }
                return;
            }
            "--suite" if i + 1 < args.len() => {
                suite = args[i + 1].clone();
                i += 2;
            }
            "--only" if i + 1 < args.len() => {
                only = Some(args[i + 1].clone());
                i += 2;
            }
            "--rounds" if i + 1 < args.len() => {
                rounds = args[i + 1].parse().expect("invalid --rounds");
                rounds_explicit = true;
                i += 2;
            }
            "--sqlite-page-size" if i + 1 < args.len() => {
                cfg.sqlite_page_size = args[i + 1].parse().expect("invalid --sqlite-page-size");
                i += 2;
            }
            "--sqlite-cache-mode" if i + 1 < args.len() => {
                cfg.sqlite_cache_mode = args[i + 1].clone();
                i += 2;
            }
            "--sqlite-writer-mode" if i + 1 < args.len() => {
                cfg.sqlite_writer_mode = args[i + 1].clone();
                i += 2;
            }
            "--p99-scale" if i + 1 < args.len() => {
                cfg.p99_scale = args[i + 1].parse::<usize>().expect("invalid --p99-scale").max(1);
                i += 2;
            }
            "--aa-noise" => {
                cfg.aa_noise = true;
                i += 1;
            }
            "--json" if i + 1 < args.len() => {
                json_out = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--md" if i + 1 < args.len() => {
                md_out = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            other => {
                eprintln!("Unknown argument: {}", other);
                print_help();
                std::process::exit(2);
            }
        }
    }

    if !rounds_explicit && matches!(suite.as_str(), "quick" | "scale" | "stress" | "p0" | "p1" | "all") {
        rounds = 1;
    }

    let selected: Vec<ScenarioDef> = SCENARIOS
        .iter()
        .copied()
        .filter(|s| {
            let suite_ok = match suite.as_str() {
                "all" => true,
                "quick" => matches!(
                    s.id,
                    "core_pk_read_10k"
                        | "core_insert_10k_txn"
                        | "core_join_3table"
                        | "stress_random_pk_250k"
                        | "stress_wal_recovery"
                ),
                other => s.suite == other,
            };
            let only_ok = only
                .as_ref()
                .map_or(true, |sub| s.id.contains(sub.as_str()));
            suite_ok && only_ok
        })
        .collect();

    if selected.is_empty() {
        eprintln!("No scenarios matched --suite {} --only {:?}", suite, only);
        std::process::exit(1);
    }

    let exe = std::env::current_exe().unwrap();
    let sq_api = SqliteApi::load_default()
        .expect("SQLite shared library not found (set SQLITE3_LIB or install libsqlite3)");
    let sq_ver = sq_api.version();
    let sq_compile_opts = sq_api.compile_options();
    let sq_opts_summary = sq_compile_opts.join(", ");

    let base_dir = std::env::temp_dir().join(format!("dovetail_harness_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&base_dir);
    let shared_dt_1m = base_dir.join("shared_1m.dtdb");
    let shared_sq_1m = base_dir.join("shared_1m.sqlite");

    let os = os_label();
    let cpus = cpu_threads();
    let dt_ver = env!("CARGO_PKG_VERSION");
    let right_engine = if cfg.aa_noise { "dovetail" } else { "sqlite" };

    println!("==============================================================================================================");
    if cfg.aa_noise {
        println!(
            "  DovetailDB v{} A/A Noise-Floor Calibration (DovetailDB vs DovetailDB)",
            dt_ver
        );
    } else {
        println!(
            "  DovetailDB v{} vs SQLite {} — Standard Benchmark Harness",
            dt_ver, sq_ver
        );
    }
    println!(
        "  Platform: {} | CPUs: {} | Suite: {} | Rounds: {} | p99-scale: {}x",
        os, cpus, suite, rounds, cfg.p99_scale
    );
    println!(
        "  SQLite: page_size={}B | cache={} | writer={} | OS page cache: warm/unflushed (isolated proc/run)",
        cfg.sqlite_page_size, cfg.sqlite_cache_mode, cfg.sqlite_writer_mode
    );
    println!("==============================================================================================================\n");

    // If any scale_1m read scenario is selected without scale_1m_insert, build the shared 1M DB once upfront.
    let needs_shared_1m = selected.iter().any(|s| s.uses_shared_1m_db);
    let has_1m_insert = selected.iter().any(|s| s.id == "scale_1m_insert");
    if needs_shared_1m && !has_1m_insert {
        eprintln!("[setup] Building shared 1M-row DBs for scale read scenarios...");
        let _ = spawn_worker(&exe, "scale_1m_insert", "dovetail", &shared_dt_1m, &cfg);
        let _ = spawn_worker(&exe, "scale_1m_insert", right_engine, &shared_sq_1m, &cfg);
    }

    let mut rows: Vec<AggRow> = Vec::with_capacity(selected.len());
    for def in &selected {
        let mut dt_runs = Vec::with_capacity(rounds);
        let mut sq_runs = Vec::with_capacity(rounds);

        let dt_db = if def.uses_shared_1m_db {
            shared_dt_1m.clone()
        } else {
            base_dir.join(format!("{}_a.dtdb", def.id))
        };
        let sq_db = if def.uses_shared_1m_db {
            shared_sq_1m.clone()
        } else {
            base_dir.join(format!("{}_b.sqlite", def.id))
        };

        let mut dt_err: Option<String> = None;
        let mut sq_err: Option<String> = None;
        for r in 0..rounds {
            // Alternate A/B order across rounds to eliminate OS page-cache / thermal bias!
            if r % 2 == 0 {
                if dt_err.is_none() {
                    match spawn_worker(&exe, def.id, "dovetail", &dt_db, &cfg) {
                        Ok(res) => dt_runs.push(res),
                        Err(e) => dt_err = Some(e),
                    }
                }
                if sq_err.is_none() {
                    match spawn_worker(&exe, def.id, right_engine, &sq_db, &cfg) {
                        Ok(res) => sq_runs.push(res),
                        Err(e) => sq_err = Some(e),
                    }
                }
            } else {
                if sq_err.is_none() {
                    match spawn_worker(&exe, def.id, right_engine, &sq_db, &cfg) {
                        Ok(res) => sq_runs.push(res),
                        Err(e) => sq_err = Some(e),
                    }
                }
                if dt_err.is_none() {
                    match spawn_worker(&exe, def.id, "dovetail", &dt_db, &cfg) {
                        Ok(res) => dt_runs.push(res),
                        Err(e) => dt_err = Some(e),
                    }
                }
            }
        }

        let (dt_p25, dt_ms, dt_p75) = iqr_f64(dt_runs.iter().map(|x| x.elapsed_ms).collect());
        let (sq_p25, sq_ms, sq_p75) = iqr_f64(sq_runs.iter().map(|x| x.elapsed_ms).collect());
        let dt_p99 = median_f64(dt_runs.iter().map(|x| x.p99_ms).collect());
        let sq_p99 = median_f64(sq_runs.iter().map(|x| x.p99_ms).collect());
        let dt_peak_mib = median_f64(dt_runs.iter().map(|x| mib_usize(x.peak_rss_bytes)).collect());
        let sq_peak_mib = median_f64(sq_runs.iter().map(|x| mib_usize(x.peak_rss_bytes)).collect());
        let dt_live_mib = median_f64(dt_runs.iter().map(|x| mib_usize(x.live_rss_bytes)).collect());
        let sq_live_mib = median_f64(sq_runs.iter().map(|x| mib_usize(x.live_rss_bytes)).collect());
        let dt_disk_mib = median_f64(dt_runs.iter().map(|x| mib_u64(x.disk_bytes)).collect());
        let sq_disk_mib = median_f64(sq_runs.iter().map(|x| mib_u64(x.disk_bytes)).collect());
        let dt_note = dt_runs.last().map(|x| x.note.clone()).unwrap_or_default();
        let sq_note = sq_runs.last().map(|x| x.note.clone()).unwrap_or_default();

        if dt_err.is_some() || sq_err.is_some() {
            println!(
                "[{:<6}] {:<31} | FAILED | A: {:?} | B: {:?}",
                def.suite, def.title, dt_err, sq_err
            );
        } else {
            let ratio = if dt_ms > 0.01 { sq_ms / dt_ms } else { 1.0 };
            let b_lbl = if cfg.aa_noise { "DT2" } else { "SQ" };
            println!(
                "[{:<6}] {:<31} | DT {:>8.1}ms  {} {:>8.1}ms ({:>5.2}x) | Peak {:>6.1} vs {:>6.1} MiB | Disk {:>5.1} vs {:>5.1} MiB | DT:{}",
                def.suite,
                def.title,
                dt_ms,
                b_lbl,
                sq_ms,
                ratio,
                dt_peak_mib,
                sq_peak_mib,
                dt_disk_mib,
                sq_disk_mib,
                dt_note
            );
        }

        rows.push(AggRow {
            def: *def,
            dt_ms,
            sq_ms,
            dt_iqr: (dt_p25, dt_p75),
            sq_iqr: (sq_p25, sq_p75),
            dt_p99,
            sq_p99,
            dt_peak_mib,
            sq_peak_mib,
            dt_live_mib,
            sq_live_mib,
            dt_disk_mib,
            sq_disk_mib,
            dt_note,
            sq_note,
            dt_err,
            sq_err,
        });
    }

    cleanup_db(&shared_dt_1m);
    cleanup_db(&shared_sq_1m);
    let _ = std::fs::remove_dir_all(&base_dir);

    // Optional Markdown report
    if let Some(md_path) = md_out {
        let mut md = String::new();
        md.push_str(&format!(
            "# DovetailDB v{} vs SQLite {} — Benchmark Report ({})\n\n",
            dt_ver, sq_ver, os
        ));
        md.push_str(&format!(
            "- **Platform:** `{}` ({} threads)\n\
             - **Suite:** `{}` | **Rounds:** {} | **p99-scale:** {}x | **Mode:** {}\n\
             - **SQLite Config:** `page_size={}B`, `cache={}`, `writer={}`\n\
             - **OS Page Cache:** warm / unflushed (isolated OS process per run; not cold physical-disk I/O)\n\
             - **SQLite `compile_options`:** `{}`\n\n",
            os,
            cpus,
            suite,
            rounds,
            cfg.p99_scale,
            if cfg.aa_noise { "A/A noise floor" } else { "alternating A/B" },
            cfg.sqlite_page_size,
            cfg.sqlite_cache_mode,
            cfg.sqlite_writer_mode,
            sq_opts_summary
        ));
        if rounds >= 3 {
            md.push_str("| Suite | Benchmark | DovetailDB (med, IQR) | SQLite (med, IQR) | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |\n");
        } else {
            md.push_str("| Suite | Benchmark | DovetailDB | SQLite | Speedup | DT Peak RAM | SQ Peak RAM | DT Disk | SQ Disk | Notes |\n");
        }
        md.push_str("|---|---|---:|---:|---:|---:|---:|---:|---:|---|\n");
        for r in &rows {
            if r.dt_err.is_some() || r.sq_err.is_some() {
                md.push_str(&format!(
                    "| {} | {} | FAIL | FAIL | — | — | — | — | — | DT: {:?} / SQ: {:?} |\n",
                    r.def.suite, r.def.title, r.dt_err, r.sq_err
                ));
                continue;
            }
            let ratio = if r.dt_ms > 0.01 { r.sq_ms / r.dt_ms } else { 1.0 };
            let (dt_col, sq_col) = if rounds >= 3 {
                (
                    format!("{:.1} ms ({:.1}–{:.1})", r.dt_ms, r.dt_iqr.0, r.dt_iqr.1),
                    format!("{:.1} ms ({:.1}–{:.1})", r.sq_ms, r.sq_iqr.0, r.sq_iqr.1),
                )
            } else {
                (format!("{:.1} ms", r.dt_ms), format!("{:.1} ms", r.sq_ms))
            };
            md.push_str(&format!(
                "| {} | {} | {} | {} | **{:.2}x** | {:.1} MiB | {:.1} MiB | {:.1} MiB | {:.1} MiB | DT: {} / SQ: {} |\n",
                r.def.suite,
                r.def.title,
                dt_col,
                sq_col,
                ratio,
                r.dt_peak_mib,
                r.sq_peak_mib,
                r.dt_disk_mib,
                r.sq_disk_mib,
                r.dt_note,
                r.sq_note
            ));
        }
        std::fs::write(&md_path, md).expect("failed to write markdown report");
        println!("\nWrote Markdown report: {}", md_path.display());
    }

    // Optional JSON report
    if let Some(json_path) = json_out {
        let mut j = String::new();
        j.push_str("{\n");
        j.push_str(&format!("  \"dovetail_version\": \"{}\",\n", json_escape(dt_ver)));
        j.push_str(&format!("  \"sqlite_version\": \"{}\",\n", json_escape(&sq_ver)));
        j.push_str(&format!("  \"sqlite_page_size\": {},\n", cfg.sqlite_page_size));
        j.push_str(&format!("  \"sqlite_cache_mode\": \"{}\",\n", json_escape(&cfg.sqlite_cache_mode)));
        j.push_str(&format!("  \"sqlite_writer_mode\": \"{}\",\n", json_escape(&cfg.sqlite_writer_mode)));
        j.push_str(&format!("  \"sqlite_compile_options\": \"{}\",\n", json_escape(&sq_opts_summary)));
        j.push_str("  \"os_page_cache\": \"warm_unflushed\",\n");
        j.push_str(&format!("  \"p99_scale\": {},\n", cfg.p99_scale));
        j.push_str(&format!("  \"aa_noise\": {},\n", cfg.aa_noise));
        j.push_str(&format!("  \"platform\": \"{}\",\n", json_escape(&os)));
        j.push_str(&format!("  \"cpus\": {},\n", cpus));
        j.push_str(&format!("  \"suite\": \"{}\",\n", json_escape(&suite)));
        j.push_str(&format!("  \"rounds\": {},\n", rounds));
        j.push_str("  \"results\": [\n");
        for (idx, r) in rows.iter().enumerate() {
            let comma = if idx + 1 < rows.len() { "," } else { "" };
            let ratio = if r.dt_ms > 0.01 { r.sq_ms / r.dt_ms } else { 1.0 };
            let dt_err_json = r
                .dt_err
                .as_ref()
                .map(|s| format!("\"{}\"", json_escape(s)))
                .unwrap_or_else(|| "null".into());
            let sq_err_json = r
                .sq_err
                .as_ref()
                .map(|s| format!("\"{}\"", json_escape(s)))
                .unwrap_or_else(|| "null".into());
            j.push_str(&format!(
                "    {{\"id\":\"{}\",\"suite\":\"{}\",\"title\":\"{}\",\"dt_ms\":{:.3},\"dt_p25_ms\":{:.3},\"dt_p75_ms\":{:.3},\"sq_ms\":{:.3},\"sq_p25_ms\":{:.3},\"sq_p75_ms\":{:.3},\"speedup\":{:.3},\"dt_p99_ms\":{:.4},\"sq_p99_ms\":{:.4},\"dt_peak_mib\":{:.2},\"sq_peak_mib\":{:.2},\"dt_live_mib\":{:.2},\"sq_live_mib\":{:.2},\"dt_disk_mib\":{:.2},\"sq_disk_mib\":{:.2},\"dt_note\":\"{}\",\"sq_note\":\"{}\",\"dt_err\":{},\"sq_err\":{}}}{}\n",
                json_escape(r.def.id),
                json_escape(r.def.suite),
                json_escape(r.def.title),
                r.dt_ms,
                r.dt_iqr.0,
                r.dt_iqr.1,
                r.sq_ms,
                r.sq_iqr.0,
                r.sq_iqr.1,
                ratio,
                r.dt_p99,
                r.sq_p99,
                r.dt_peak_mib,
                r.sq_peak_mib,
                r.dt_live_mib,
                r.sq_live_mib,
                r.dt_disk_mib,
                r.sq_disk_mib,
                json_escape(&r.dt_note),
                json_escape(&r.sq_note),
                dt_err_json,
                sq_err_json,
                comma
            ));
        }
        j.push_str("  ]\n}\n");
        std::fs::write(&json_path, j).expect("failed to write json report");
        println!("Wrote JSON report: {}", json_path.display());
    }
}
