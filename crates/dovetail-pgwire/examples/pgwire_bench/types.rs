use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Quick,
    Full,
    Soak,
}

impl Profile {
    pub fn as_str(&self) -> &'static str {
        match self {
            Profile::Quick => "quick",
            Profile::Full => "full",
            Profile::Soak => "soak",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BenchConfig {
    pub profile: Profile,
    pub server_bin: PathBuf,
    pub work_dir: PathBuf,
    pub telemetry_dir: PathBuf,
    pub soak_secs: u64,
    pub soak_profile: String,
    pub soak_workload: String,
    pub soak_clients: Option<usize>,
    pub cancel_reps: Option<usize>,
    pub ckpt_overlaps: Option<usize>,
    pub streaming_rounds: usize,
    pub pg_ref_addr: Option<std::net::SocketAddr>,
    pub pg_ref_user: String,
    pub pg_ref_pass: Option<String>,
    pub pg_ref_db: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    Partial,
}

impl Status {
    pub fn as_str(&self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Fail => "FAIL",
            Status::Partial => "PARTIAL",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScenarioReport {
    pub id: u32,
    pub name: String,
    pub category: String,
    pub status: Status,
    pub elapsed_ms: f64,
    pub primary_metric: String,
    pub p50_us: f64,
    pub p95_us: f64,
    pub p99_us: f64,
    pub server_rss_mib: f64,
    pub server_peak_rss_mib: f64,
    pub server_cpu_ms: f64,
    pub server_threads: u32,
    pub server_handles: u32,
    pub details: String,
}

impl ScenarioReport {
    pub fn print_line(&self) {
        println!(
            "[#{:02} {:<28}] {:<7} | {:>8.1} ms | {:<32} | p50={:>7.1}us p99={:>8.1}us | srvRSS={:>5.1}/{:>5.1}MiB thr={:<3} hnd={:<4} | {}",
            self.id,
            self.name,
            self.status.as_str(),
            self.elapsed_ms,
            self.primary_metric,
            self.p50_us,
            self.p99_us,
            self.server_rss_mib,
            self.server_peak_rss_mib,
            self.server_threads,
            self.server_handles,
            self.details,
        );
    }
}
