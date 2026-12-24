mod client;
mod proc_metrics;
mod server_proc;
mod suite_conc;
mod suite_conn;
mod suite_ext;
mod suite_proto;
mod suite_long;
mod suite_rel;
mod types;

use std::fs;
use std::path::PathBuf;

use crate::server_proc::resolve_server_binary;
use crate::types::{BenchConfig, Profile, ScenarioReport, Status};

fn print_help() {
    println!("DovetailDB PG Wire v3.0 Benchmark & Verification Harness (#29-#48)");
    println!();
    println!("USAGE:");
    println!("  pgwire_bench [OPTIONS]");
    println!();
    println!("OPTIONS:");
    println!("  --profile <quick|full|soak>   Workload scale (default: quick)");
    println!("  --first6                      Run recommended initial order: 34->31->39->40->42->44");
    println!("  --scenario <ID>               Run a specific scenario ID (29..46, 48..53); repeatable");
    println!("  --suite <all|conn|proto|conc|rel|ext>  Select scenario group (default: all 29..46,49..53)");
    println!("  --soak-secs <N>               Soak duration in seconds for #48 (overrides --soak-profile)");
    println!("  --soak-profile <NAME>         smoke(15s)|quick(5m)|medium(30m)|extended(2h)|overnight(8h)|endurance(24h)");
    println!("  --soak-workload <fixed|growing> Workload A (fixed 100K) or B (growing 1M) for #48 (default: fixed)");
    println!("  --soak-clients <N>            Client count override for #48 (default: 16 fixed / 32 growing)");
    println!("  --cancel-reps <N>             Override #53 repeated cancel count");
    println!("  --ckpt-overlaps <N>           Override #51 verified checkpoint-cancel overlap count");
    println!("  --streaming-rounds <N>        Override #49 independent rounds (default: 10)");
    println!("  --telemetry-dir <PATH>        Directory to save raw CSV/JSON telemetry files");
    println!("  --pg-addr <HOST:PORT>         Real PostgreSQL reference server for #52 wire-level diff");
    println!("  --pg-user <USER>              Reference PostgreSQL user (default: postgres)");
    println!("  --pg-pass <PASS>              Reference PostgreSQL password");
    println!("  --pg-db <DB>                  Reference PostgreSQL database (default: postgres)");
    println!("  --server-bin <PATH>           Path to dovetail-pgwire binary");
    println!("  --out-md <PATH>               Write Markdown report");
    println!("  --out-json <PATH>             Write JSON report");
    println!("  -h, --help                    Show help");
}

fn run_scenario(id: u32, cfg: &BenchConfig) -> Option<ScenarioReport> {
    match id {
        29 => Some(suite_conn::run_29_connection_latency(cfg)),
        30 => Some(suite_conn::run_30_connection_storm(cfg)),
        31 => Some(suite_conn::run_31_idle_connection_memory(cfg)),
        32 => Some(suite_conn::run_32_connection_churn(cfg)),
        33 => Some(suite_conn::run_33_session_isolation(cfg)),
        34 => Some(suite_proto::run_34_native_vs_pgwire(cfg)),
        35 => Some(suite_proto::run_35_prepared_pk_lookup(cfg)),
        36 => Some(suite_proto::run_36_simple_vs_extended(cfg)),
        37 => Some(suite_proto::run_37_text_vs_binary(cfg)),
        38 => Some(suite_proto::run_38_query_pipelining(cfg)),
        39 => Some(suite_conc::run_39_concurrent_readers(cfg)),
        40 => Some(suite_conc::run_40_concurrent_writers(cfg)),
        41 => Some(suite_conc::run_41_mixed_oltp(cfg)),
        42 => Some(suite_conc::run_42_slow_client_backpressure(cfg)),
        43 => Some(suite_conc::run_43_large_result_streaming(cfg)),
        44 => Some(suite_rel::run_44_transaction_disconnect(cfg)),
        45 => Some(suite_rel::run_45_protocol_error_recovery(cfg)),
        46 => Some(suite_rel::run_46_query_cancellation(cfg)),
        48 => Some(suite_rel::run_48_soak(cfg)),
        49 => Some(suite_ext::run_49_streaming_vs_materialized(cfg)),
        50 => Some(suite_ext::run_50_high_cardinality_group_by(cfg)),
        51 => Some(suite_ext::run_51_cancel_during_checkpoint(cfg)),
        52 => Some(suite_ext::run_52_pg_wire_diff(cfg)),
        53 => Some(suite_ext::run_53_repeated_cancellation(cfg)),
        60 => Some(suite_long::run_60_long_soak(cfg)),
        _ => None,
    }
}

fn render_markdown(cfg: &BenchConfig, reports: &[ScenarioReport]) -> String {
    let os = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let pass_cnt = reports.iter().filter(|r| r.status == Status::Pass).count();
    let fail_cnt = reports.iter().filter(|r| r.status == Status::Fail).count();
    let mut md = String::new();
    md.push_str("# DovetailDB PG Wire Benchmark & Verification Report\n\n");
    md.push_str(&format!(
        "- **Platform:** `{}` ({} logical CPUs)\n- **Profile:** `{}`\n- **Server Binary:** `{}` (separate OS process)\n- **Summary:** `{}/{} PASS` (`{} FAIL`)\n\n",
        os,
        cpus,
        cfg.profile.as_str(),
        cfg.server_bin.display(),
        pass_cnt,
        reports.len(),
        fail_cnt
    ));
    md.push_str("| ID | Scenario | Status | Elapsed | Primary Metric | p50 | p99 | Srv RSS / Peak | Srv CPU | Thr/Hnd | Details |\n");
    md.push_str("|---:|---|---|---:|---|---:|---:|---:|---:|---:|---|\n");
    for r in reports {
        let p50_s = if r.p50_us > 0.0 { format!("{:.1} us", r.p50_us) } else { "-".into() };
        let p99_s = if r.p99_us > 0.0 { format!("{:.1} us", r.p99_us) } else { "-".into() };
        md.push_str(&format!(
            "| #{} | {} | **{}** | {:.1} ms | {} | {} | {} | {:.1} / {:.1} MiB | {:.0} ms | {} / {} | {} |\n",
            r.id,
            r.name,
            r.status.as_str(),
            r.elapsed_ms,
            r.primary_metric,
            p50_s,
            p99_s,
            r.server_rss_mib,
            r.server_peak_rss_mib,
            r.server_cpu_ms,
            r.server_threads,
            r.server_handles,
            r.details.replace('|', "/")
        ));
    }
    md
}

fn render_json(cfg: &BenchConfig, reports: &[ScenarioReport]) -> String {
    let esc = |s: &str| -> String {
        s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', " ")
    };
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!("  \"os\": \"{}-{}\",\n", std::env::consts::OS, std::env::consts::ARCH));
    out.push_str(&format!("  \"profile\": \"{}\",\n", cfg.profile.as_str()));
    out.push_str("  \"results\": [\n");
    for (idx, r) in reports.iter().enumerate() {
        out.push_str(&format!(
            "    {{\"id\": {}, \"name\": \"{}\", \"category\": \"{}\", \"status\": \"{}\", \"elapsed_ms\": {:.3}, \"primary_metric\": \"{}\", \"p50_us\": {:.3}, \"p95_us\": {:.3}, \"p99_us\": {:.3}, \"server_rss_mib\": {:.3}, \"server_peak_rss_mib\": {:.3}, \"server_cpu_ms\": {:.3}, \"server_threads\": {}, \"server_handles\": {}, \"details\": \"{}\"}}{}\n",
            r.id,
            esc(&r.name),
            esc(&r.category),
            r.status.as_str(),
            r.elapsed_ms,
            esc(&r.primary_metric),
            r.p50_us,
            r.p95_us,
            r.p99_us,
            r.server_rss_mib,
            r.server_peak_rss_mib,
            r.server_cpu_ms,
            r.server_threads,
            r.server_handles,
            esc(&r.details),
            if idx + 1 < reports.len() { "," } else { "" }
        ));
    }
    out.push_str("  ]\n}\n");
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return;
    }

    let mut profile = Profile::Quick;
    let mut scenarios: Vec<u32> = Vec::new();
    let mut suite = "all".to_string();
    let mut first6 = false;
    let mut soak_secs: Option<u64> = None;
    let mut soak_profile = "smoke".to_string();
    let mut soak_workload = "fixed".to_string();
    let mut soak_clients: Option<usize> = None;
    let mut cancel_reps: Option<usize> = None;
    let mut ckpt_overlaps: Option<usize> = None;
    let mut streaming_rounds: usize = 10;
    let mut telemetry_dir: Option<PathBuf> = None;
    let mut pg_ref_addr: Option<std::net::SocketAddr> = None;
    let mut pg_ref_user = "postgres".to_string();
    let mut pg_ref_pass: Option<String> = None;
    let mut pg_ref_db = "postgres".to_string();
    let mut server_bin_override: Option<PathBuf> = None;
    let mut out_md: Option<PathBuf> = None;
    let mut out_json: Option<PathBuf> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                i += 1;
                match args.get(i).map(|s| s.as_str()) {
                    Some("quick") => profile = Profile::Quick,
                    Some("full") => profile = Profile::Full,
                    Some("soak") => profile = Profile::Soak,
                    other => {
                        eprintln!("Invalid --profile: {:?}", other);
                        std::process::exit(1);
                    }
                }
            }
            "--first6" => first6 = true,
            "--scenario" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse::<u32>().ok()) {
                    scenarios.push(v);
                } else {
                    eprintln!("Invalid --scenario ID");
                    std::process::exit(1);
                }
            }
            "--suite" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    suite = v.clone();
                }
            }
            "--soak-secs" => {
                i += 1;
                soak_secs = args.get(i).and_then(|s| s.parse::<u64>().ok());
            }
            "--soak-profile" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    soak_profile = v.to_ascii_lowercase();
                }
            }
            "--soak-workload" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    soak_workload = v.to_ascii_lowercase();
                }
            }
            "--soak-clients" => {
                i += 1;
                soak_clients = args.get(i).and_then(|s| s.parse::<usize>().ok());
            }
            "--cancel-reps" => {
                i += 1;
                cancel_reps = args.get(i).and_then(|s| s.parse::<usize>().ok());
            }
            "--ckpt-overlaps" => {
                i += 1;
                ckpt_overlaps = args.get(i).and_then(|s| s.parse::<usize>().ok());
            }
            "--streaming-rounds" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse::<usize>().ok()) {
                    streaming_rounds = v.max(1);
                }
            }
            "--telemetry-dir" => {
                i += 1;
                telemetry_dir = args.get(i).map(PathBuf::from);
            }
            "--pg-addr" => {
                i += 1;
                pg_ref_addr = args.get(i).and_then(|s| s.parse().ok());
            }
            "--pg-user" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    pg_ref_user = v.clone();
                }
            }
            "--pg-pass" => {
                i += 1;
                pg_ref_pass = args.get(i).cloned();
            }
            "--pg-db" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    pg_ref_db = v.clone();
                }
            }
            "--server-bin" => {
                i += 1;
                server_bin_override = args.get(i).map(PathBuf::from);
            }
            "--out-md" => {
                i += 1;
                out_md = args.get(i).map(PathBuf::from);
            }
            "--out-json" => {
                i += 1;
                out_json = args.get(i).map(PathBuf::from);
            }
            other => {
                eprintln!("Unknown argument: {}", other);
                std::process::exit(1);
            }
        }
        i += 1;
    }

    let server_bin = resolve_server_binary(server_bin_override.as_deref());
    if !server_bin.exists() {
        eprintln!(
            "ERROR: dovetail-pgwire server binary not found at '{}'. Build it first with: cargo build --release -p dovetail-pgwire",
            server_bin.display()
        );
        std::process::exit(1);
    }

    let work_dir = std::env::temp_dir().join(format!("dovetail_pgw_bench_{}", proc_metrics::current_pid()));
    let _ = fs::create_dir_all(&work_dir);
    let t_dir = telemetry_dir.unwrap_or_else(|| work_dir.clone());
    let _ = fs::create_dir_all(&t_dir);

    let profile_secs = match soak_profile.as_str() {
        "smoke" => 15,
        "quick" => 300,
        "medium" => 1_800,
        "extended" => 7_200,
        "overnight" => 28_800,
        "endurance" | "endurance24" => 86_400,
        "endurance48" => 172_800,
        _ => if profile == Profile::Soak { 300 } else { 15 },
    };

    let cfg = BenchConfig {
        profile,
        server_bin,
        work_dir: work_dir.clone(),
        telemetry_dir: t_dir,
        soak_secs: soak_secs.unwrap_or(profile_secs),
        soak_profile,
        soak_workload,
        soak_clients,
        cancel_reps,
        ckpt_overlaps,
        streaming_rounds,
        pg_ref_addr,
        pg_ref_user,
        pg_ref_pass,
        pg_ref_db,
    };

    let selected: Vec<u32> = if !scenarios.is_empty() {
        scenarios
    } else if first6 {
        vec![34, 31, 39, 40, 42, 44]
    } else if profile == Profile::Soak {
        vec![48]
    } else {
        match suite.as_str() {
            // Keep #32 Connection Churn LAST so its ephemeral-port TIME_WAIT never impacts later tests
            "conn" => vec![29, 30, 31, 33, 32],
            "proto" => vec![34, 35, 36, 37, 38],
            "conc" => vec![39, 40, 41, 42, 43],
            "rel" => vec![44, 45, 46, 48],
            "ext" => vec![52, 45, 49, 46, 51, 53, 50],
            _ => vec![34, 31, 39, 40, 42, 44, 29, 30, 33, 35, 36, 37, 38, 41, 43, 45, 46, 49, 50, 51, 52, 53, 32],
        }
    };

    println!(
        "=== DovetailDB PG Wire Harness | OS={}-{} | profile={} | server={} ===",
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg.profile.as_str(),
        cfg.server_bin.display()
    );

    let mut reports = Vec::with_capacity(selected.len());
    for id in selected {
        if let Some(rep) = run_scenario(id, &cfg) {
            rep.print_line();
            reports.push(rep);
        } else {
            eprintln!("Unknown scenario ID: {}", id);
        }
    }

    let pass_cnt = reports.iter().filter(|r| r.status == Status::Pass).count();
    let fail_cnt = reports.iter().filter(|r| r.status == Status::Fail).count();
    println!(
        "=== DONE: {}/{} PASS ({} FAIL) ===",
        pass_cnt,
        reports.len(),
        fail_cnt
    );

    if let Some(p) = out_md {
        let md = render_markdown(&cfg, &reports);
        if let Err(e) = fs::write(&p, md) {
            eprintln!("Failed writing {}: {}", p.display(), e);
        } else {
            println!("Wrote Markdown report: {}", p.display());
        }
    }
    if let Some(p) = out_json {
        let js = render_json(&cfg, &reports);
        if let Err(e) = fs::write(&p, js) {
            eprintln!("Failed writing {}: {}", p.display(), e);
        } else {
            println!("Wrote JSON report: {}", p.display());
        }
    }
    let _ = fs::remove_dir_all(&work_dir);
}
