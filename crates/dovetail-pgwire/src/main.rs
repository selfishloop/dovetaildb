use std::sync::Arc;

use dovetail_common::parse_hex_key_32;
use dovetail_db::{Database, DatabaseOptions};
use dovetail_pgwire::{PgServerConfig, PgWireServer};

#[global_allocator]
static MEMORY: dovetail_common::memory::Memory = dovetail_common::memory::Memory;

fn print_usage() {
    println!("DovetailDB PostgreSQL Wire Protocol v3.0 Adapter (dovetail-pgwire)");
    println!();
    println!("USAGE:");
    println!("  dovetail-pgwire <database.dtdb> [OPTIONS]");
    println!();
    println!("OPTIONS:");
    println!("  --host <ADDR>             Bind host address (default: 127.0.0.1)");
    println!("  --port <PORT>             TCP port (default: 5432)");
    println!("  --unix-socket <PATH>      Optional Unix Domain Socket path (Linux/Unix, e.g. /tmp/.s.PGSQL.5432)");
    println!("  --user <USER>             Username for auth (default: postgres)");
    println!("  --password <PASS>         Optional cleartext password (default: trust local)");
    println!("  --encryption-key <HEX64>  Optional 64-hex-char ChaCha20-Poly1305 AEAD key");
    println!("  --max-connections <N>     Maximum concurrent client sessions (default: 1024)");
    println!("  --cache-size <SIZE>       Memory for pages of each database, e.g. 256MB or 1GB (default: 128MB)");
    println!("  --checkpoint-size <SIZE>  Size of the log at which changes are brought to the database file (default: 64MB).");
    println!("                            More means fewer writes, but a larger log and a longer start after a crash");
    println!("  --old-rows-size <SIZE>    Memory for old versions of rows that open transactions still see (default: 64MB).");
    println!("                            More of them go to temporary files next to the database");
    println!("  --read-only               Open database in shared read-only mode");
    println!("  --log-queries             Log incoming SQL queries and errors to stderr");
    println!("  --no-allocator-tuning     Disable automatic Linux/glibc M_ARENA_MAX tuning and memory trimming (or set DOVETAIL_DISABLE_ALLOCATOR_TUNING=1)");
    println!("  -h, --help                Show this help message");
    println!();
    println!("EXAMPLES:");
    println!("  dovetail-pgwire app.dtdb --port 5432");
    println!("  psql -h 127.0.0.1 -p 5432 -U postgres -d dovetail");
}

/// Decision outcome for standalone `dovetail-pgwire` Linux/glibc allocator tuning.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AllocatorTuningDecision {
    ApplyArenaMax(i32),
    Skip(&'static str),
}

const KNOWN_ALT_ALLOCATORS: &[&str] = &[
    "jemalloc",
    "mimalloc",
    "tcmalloc",
    "rpmalloc",
    "snmalloc",
    "scudo",
    "hoard",
];

fn contains_alt_allocator(haystack: &str) -> bool {
    let lower = haystack.to_ascii_lowercase();
    KNOWN_ALT_ALLOCATORS.iter().any(|name| lower.contains(name))
}

fn disable_env_is_truthy(val: Option<&str>) -> bool {
    let Some(raw) = val else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    !matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

fn decide_glibc_allocator_tuning(
    cli_disabled: bool,
    disable_env: Option<&str>,
    malloc_arena_max_env: Option<&str>,
    glibc_tunables_env: Option<&str>,
    ld_preload_env: Option<&str>,
    proc_maps: Option<&str>,
    vcpu_count: usize,
) -> AllocatorTuningDecision {
    if cli_disabled {
        return AllocatorTuningDecision::Skip("disabled via --no-allocator-tuning");
    }
    if disable_env_is_truthy(disable_env) {
        return AllocatorTuningDecision::Skip("disabled via DOVETAIL_DISABLE_ALLOCATOR_TUNING");
    }
    if malloc_arena_max_env.map_or(false, |v| !v.trim().is_empty()) {
        return AllocatorTuningDecision::Skip("MALLOC_ARENA_MAX already set by user");
    }
    if glibc_tunables_env.map_or(false, |v| v.contains("glibc.malloc.arena_max")) {
        return AllocatorTuningDecision::Skip("GLIBC_TUNABLES already sets glibc.malloc.arena_max");
    }
    if ld_preload_env.map_or(false, contains_alt_allocator) {
        return AllocatorTuningDecision::Skip("alternative allocator detected in LD_PRELOAD");
    }
    if proc_maps.map_or(false, contains_alt_allocator) {
        return AllocatorTuningDecision::Skip("alternative allocator detected in process mappings");
    }
    if vcpu_count == 0 || vcpu_count > 8 {
        return AllocatorTuningDecision::Skip(
            "host exceeds 8 vCPU threshold (keeping system default)",
        );
    }
    if vcpu_count <= 4 {
        AllocatorTuningDecision::ApplyArenaMax(2)
    } else {
        // Measured on 8 vCPU (n2-standard-8, 3-round confirmation): M_ARENA_MAX=4 cuts Peak RSS
        // by -54.2% (83.0 -> 38.0 MiB) while improving TPS (+1.1%) and Write p99 (-2.1%),
        // avoiding the +15.4% Read p99 arena-lock contention observed with M_ARENA_MAX=2.
        AllocatorTuningDecision::ApplyArenaMax(4)
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn maybe_configure_allocator(cli_disabled: bool) -> String {
    // glibc <malloc.h>: #define M_ARENA_MAX -8
    const M_ARENA_MAX: i32 = -8;
    extern "C" {
        fn mallopt(param: i32, value: i32) -> i32;
    }

    let disable_env = std::env::var("DOVETAIL_DISABLE_ALLOCATOR_TUNING").ok();
    let arena_env = std::env::var("MALLOC_ARENA_MAX").ok();
    let tunables_env = std::env::var("GLIBC_TUNABLES").ok();
    let preload_env = std::env::var("LD_PRELOAD").ok();
    let proc_maps = std::fs::read_to_string("/proc/self/maps").ok();
    let vcpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);

    match decide_glibc_allocator_tuning(
        cli_disabled,
        disable_env.as_deref(),
        arena_env.as_deref(),
        tunables_env.as_deref(),
        preload_env.as_deref(),
        proc_maps.as_deref(),
        vcpus,
    ) {
        AllocatorTuningDecision::ApplyArenaMax(target) => {
            // SAFETY: Calling glibc `mallopt(M_ARENA_MAX, target)` before worker threads start
            // and before large allocations occur; return value is checked and non-fatal.
            let rc = unsafe { mallopt(M_ARENA_MAX, target) };
            if rc == 1 {
                format!("glibc mallopt(M_ARENA_MAX={}) [vCPUs={}]", target, vcpus)
            } else {
                eprintln!(
                    "WARNING: glibc mallopt(M_ARENA_MAX, {}) returned {} (continuing with system default)",
                    target, rc
                );
                format!("system default (mallopt returned {})", rc)
            }
        }
        AllocatorTuningDecision::Skip(reason) => {
            format!("system default ({})", reason)
        }
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn maybe_configure_allocator(_cli_disabled: bool) -> String {
    let _ = decide_glibc_allocator_tuning;
    "system default (non-linux-gnu target)".to_string()
}

/// Decides when the memory that glibc keeps after large queries is given back to the system.
struct TrimPolicy {
    /// The least memory in use after a trim, in bytes.
    lowest: u64,
    /// Checks to skip because the last trim freed little.
    skip: u32,
}

impl TrimPolicy {
    const SLACK: u64 = 32 << 20;
    const SKIP_AFTER_USELESS_TRIM: u32 = 6;

    fn wants_trim(&mut self, resident: u64) -> bool {
        if self.skip > 0 {
            self.skip -= 1;
            return false;
        }
        resident > self.lowest.saturating_add(Self::SLACK)
    }

    fn trimmed(&mut self, before: u64, after: u64) {
        self.lowest = if self.lowest == 0 { after } else { self.lowest.min(after) };
        if before.saturating_sub(after) < Self::SLACK / 4 {
            self.skip = Self::SKIP_AFTER_USELESS_TRIM;
        }
    }
}

/// glibc returns only the end of its heaps by itself. One small block that is still in use there
/// keeps everything a large query has freed in front of it.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn spawn_memory_trimmer() {
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    fn resident() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let kib = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
        Some(kib.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()? << 10)
    }
    let trimmer = || {
        let mut policy = TrimPolicy { lowest: 0, skip: 0 };
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let Some(before) = resident() else { return };
            if policy.wants_trim(before) {
                // SAFETY: may be called at any time from any thread.
                unsafe { malloc_trim(0) };
                policy.trimmed(before, resident().unwrap_or(before));
            }
        }
    };
    let _ = std::thread::Builder::new()
        .name("memory-trimmer".into())
        .stack_size(64 << 10)
        .spawn(trimmer);
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn spawn_memory_trimmer() {
    let _ = (TrimPolicy::wants_trim, TrimPolicy::trimmed);
    let _ = TrimPolicy { lowest: 0, skip: 0 };
}

const PAGE_BYTES: u64 = 16 << 10;
const MIN_CACHE_BYTES: u64 = 4 << 20;
const MIN_CHECKPOINT_BYTES: u64 = 1 << 20;
const MIN_OLD_ROWS_BYTES: u64 = 1 << 20;
/// More than a program that has the database inside gets: a server has many clients, and more memory.
const DEFAULT_CACHE_BYTES: u64 = 128 << 20;
const DEFAULT_CHECKPOINT_BYTES: u64 = 64 << 20;

fn default_options() -> DatabaseOptions {
    DatabaseOptions {
        buffer_pool_pages: (DEFAULT_CACHE_BYTES / PAGE_BYTES) as usize,
        wal_checkpoint_threshold_bytes: DEFAULT_CHECKPOINT_BYTES,
        // As in PostgreSQL, where `lock_timeout` is 0.
        lock_wait: std::time::Duration::MAX,
        ..DatabaseOptions::default()
    }
}

/// Reads a size like `256MB` or `1GB`. As in PostgreSQL, 1 MB is 1024 * 1024 bytes. The unit is required.
fn parse_size(text: &str, least: u64) -> Result<u64, String> {
    const MOST: u64 = 1 << 40;
    let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (number, unit) = text.split_at(digits);
    let shift = match unit.trim().to_ascii_uppercase().as_str() {
        "MB" => 20,
        "GB" => 30,
        _ => return Err(format!("'{text}' is not a size like 256MB or 1GB")),
    };
    let number: u64 = number.parse().map_err(|_| format!("'{text}' is not a size like 256MB or 1GB"))?;
    match number.checked_mul(1 << shift) {
        Some(bytes) if (least..=MOST).contains(&bytes) => Ok(bytes),
        _ => Err(format!("'{text}' is not between {}MB and 1024GB", least >> 20)),
    }
}

fn size_option(name: &str, value: Option<&String>, least: u64) -> u64 {
    let Some(value) = value else {
        eprintln!("Error: {name} requires a value");
        std::process::exit(1);
    };
    parse_size(value, least).unwrap_or_else(|e| {
        eprintln!("Error: invalid {name}: {e}");
        std::process::exit(1);
    })
}

fn main() {
    // Apply guarded glibc arena tuning BEFORE opening the database, allocating the buffer pool,
    // or spawning any worker threads!
    let cli_disable_allocator_tuning = std::env::args()
        .skip(1)
        .any(|a| a == "--no-allocator-tuning");
    let allocator_status = maybe_configure_allocator(cli_disable_allocator_tuning);
    let disable_env = std::env::var("DOVETAIL_DISABLE_ALLOCATOR_TUNING").ok();
    if !cli_disable_allocator_tuning && !disable_env_is_truthy(disable_env.as_deref()) {
        spawn_memory_trimmer();
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return;
    }

    let mut db_path: Option<String> = None;
    let mut cfg = PgServerConfig::default();
    let mut db_opts = default_options();

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    cfg.host = v.clone();
                } else {
                    eprintln!("Error: --host requires a value");
                    std::process::exit(1);
                }
            }
            "--port" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    cfg.port = v.parse::<u16>().unwrap_or_else(|_| {
                        eprintln!("Error: invalid --port '{}'", v);
                        std::process::exit(1);
                    });
                } else {
                    eprintln!("Error: --port requires a value");
                    std::process::exit(1);
                }
            }
            "--unix-socket" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    cfg.unix_socket = Some(std::path::PathBuf::from(v));
                } else {
                    eprintln!("Error: --unix-socket requires a path value");
                    std::process::exit(1);
                }
            }
            "--user" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    cfg.username = v.clone();
                } else {
                    eprintln!("Error: --user requires a value");
                    std::process::exit(1);
                }
            }
            "--password" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    cfg.password = Some(v.clone());
                } else {
                    eprintln!("Error: --password requires a value");
                    std::process::exit(1);
                }
            }
            "--encryption-key" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    match parse_hex_key_32(v) {
                        Ok(k) => db_opts.encryption_key = Some(k),
                        Err(e) => {
                            eprintln!("Error: invalid --encryption-key: {}", e);
                            std::process::exit(1);
                        }
                    }
                } else {
                    eprintln!("Error: --encryption-key requires a 64-char hex value");
                    std::process::exit(1);
                }
            }
            "--max-connections" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    cfg.max_connections = v.parse::<usize>().unwrap_or_else(|_| {
                        eprintln!("Error: invalid --max-connections '{}'", v);
                        std::process::exit(1);
                    }).max(1);
                } else {
                    eprintln!("Error: --max-connections requires a value");
                    std::process::exit(1);
                }
            }
            "--cache-size" => {
                i += 1;
                let bytes = size_option("--cache-size", args.get(i), MIN_CACHE_BYTES);
                db_opts.buffer_pool_pages = (bytes / PAGE_BYTES) as usize;
            }
            "--checkpoint-size" => {
                i += 1;
                db_opts.wal_checkpoint_threshold_bytes = size_option("--checkpoint-size", args.get(i), MIN_CHECKPOINT_BYTES);
            }
            "--old-rows-size" => {
                i += 1;
                db_opts.old_versions_bytes = size_option("--old-rows-size", args.get(i), MIN_OLD_ROWS_BYTES) as usize;
            }
            "--read-only" => {
                db_opts.read_only = true;
                cfg.read_only = true;
            }
            "--log-queries" => {
                cfg.log_queries = true;
            }
            "--no-allocator-tuning" => {}
            flag if flag.starts_with('-') => {
                eprintln!("Unknown option '{}'. Use --help.", flag);
                std::process::exit(1);
            }
            positional => {
                db_path = Some(positional.to_owned());
            }
        }
        i += 1;
    }

    let Some(path) = db_path else {
        eprintln!("Error: missing <database.dtdb> path. Use --help.");
        std::process::exit(1);
    };

    let db = match Database::open(&path, db_opts) {
        Ok(d) => Arc::new(d),
        Err(e) => {
            eprintln!("Failed to open database '{}': {}", path, e);
            std::process::exit(1);
        }
    };

    if cfg.password.is_none()
        && cfg.host != "127.0.0.1"
        && cfg.host != "localhost"
        && cfg.host != "::1"
    {
        eprintln!(
            "WARNING: Binding to non-loopback host '{}' without --password (trust auth). Use --password on untrusted networks.",
            cfg.host
        );
    }

    let auth_desc = if cfg.password.is_some() {
        "cleartext password"
    } else {
        "trust (local)"
    };
    let user_disp = cfg.username.clone();
    let server = match PgWireServer::bind(db, cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to bind PostgreSQL wire server: {}", e);
            std::process::exit(1);
        }
    };
    let addr = server.local_addr().unwrap();

    println!("DovetailDB PostgreSQL Wire Protocol v3.0 Server ready!");
    println!("  Database : {}", path);
    println!("  Listen   : {}", addr);
    if let Some(sock) = server.unix_socket_path() {
        println!("  UnixSock : {}", sock.display());
    }
    println!("  Auth     : {} (user='{}')", auth_desc, user_disp);
    println!("  Allocator: {}", allocator_status);
    println!(
        "  Connect  : psql -h {} -p {} -U {} -d dovetail",
        addr.ip(),
        addr.port(),
        user_disp
    );
    println!("  Tools    : DBeaver / DataGrip / TablePlus / pgAdmin / psycopg / node-postgres");

    if let Err(e) = server.serve() {
        eprintln!("Server error: {}", e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::{decide_glibc_allocator_tuning, AllocatorTuningDecision};

    #[test]
    fn the_server_has_larger_defaults_than_the_library() {
        let (server, library) = (super::default_options(), dovetail_db::DatabaseOptions::default());
        assert_eq!((server.buffer_pool_pages, server.wal_checkpoint_threshold_bytes), (8192, 64 << 20));
        assert_eq!((server.lock_wait, library.lock_wait), (std::time::Duration::MAX, std::time::Duration::from_secs(5)));
        assert_eq!((library.buffer_pool_pages, library.wal_checkpoint_threshold_bytes), (4096, 32 << 20));
    }

    #[test]
    fn sizes_have_a_unit_and_limits() {
        use super::{parse_size, MIN_CACHE_BYTES, MIN_CHECKPOINT_BYTES};
        assert_eq!(parse_size("256MB", MIN_CACHE_BYTES), Ok(256 << 20));
        assert_eq!(parse_size("1 gb", MIN_CACHE_BYTES), Ok(1 << 30));
        assert_eq!(parse_size("4MB", MIN_CACHE_BYTES), Ok(4 << 20));
        assert_eq!(parse_size("1MB", MIN_CHECKPOINT_BYTES), Ok(1 << 20));
        for wrong in ["", "256", "MB", "-1MB", "1.5GB", "256KB", "3MB", "0MB", "1025GB", "99999999999999999999GB", "18446744073709551615GB", "64MBé"] {
            assert!(parse_size(wrong, MIN_CACHE_BYTES).is_err(), "{wrong}");
        }
    }

    #[test]
    fn memory_is_trimmed_after_growth_and_not_again_while_that_frees_nothing() {
        use super::TrimPolicy;
        const MIB: u64 = 1 << 20;
        let mut policy = TrimPolicy { lowest: 0, skip: 0 };
        assert!(!policy.wants_trim(20 * MIB));
        assert!(policy.wants_trim(90 * MIB));
        policy.trimmed(90 * MIB, 88 * MIB); // the buffer pool, still in use
        for _ in 0..TrimPolicy::SKIP_AFTER_USELESS_TRIM {
            assert!(!policy.wants_trim(400 * MIB));
        }
        assert!(policy.wants_trim(400 * MIB));
        policy.trimmed(400 * MIB, 95 * MIB);
        assert!(!policy.wants_trim(110 * MIB));
        assert!(policy.wants_trim(130 * MIB));
        // Trimmed while a large query ran: tried again after it has ended, without more growth.
        policy.trimmed(400 * MIB, 380 * MIB);
        assert!(policy.wants_trim(380 * MIB));
    }

    #[test]
    fn allocator_tuning_applies_tiered_policy_up_to_8_vcpus_when_unguarded() {
        // 1..=4 vCPUs -> M_ARENA_MAX=2
        assert_eq!(
            decide_glibc_allocator_tuning(false, None, None, None, None, None, 1),
            AllocatorTuningDecision::ApplyArenaMax(2)
        );
        assert_eq!(
            decide_glibc_allocator_tuning(false, None, None, None, None, None, 4),
            AllocatorTuningDecision::ApplyArenaMax(2)
        );
        // Empty or false disable env still applies
        assert_eq!(
            decide_glibc_allocator_tuning(false, Some("0"), Some(""), Some("glibc.malloc.mmap_threshold=131072"), Some(""), Some("/lib/x86_64-linux-gnu/libc.so.6"), 4),
            AllocatorTuningDecision::ApplyArenaMax(2)
        );
        // 5..=8 vCPUs -> M_ARENA_MAX=4
        assert_eq!(
            decide_glibc_allocator_tuning(false, None, None, None, None, None, 5),
            AllocatorTuningDecision::ApplyArenaMax(4)
        );
        assert_eq!(
            decide_glibc_allocator_tuning(false, None, None, None, None, None, 8),
            AllocatorTuningDecision::ApplyArenaMax(4)
        );
    }

    #[test]
    fn allocator_tuning_respects_all_override_and_safety_guards() {
        // 1. CLI opt-out
        assert!(matches!(
            decide_glibc_allocator_tuning(true, None, None, None, None, None, 4),
            AllocatorTuningDecision::Skip(_)
        ));
        // 2. Env opt-out
        assert!(matches!(
            decide_glibc_allocator_tuning(false, Some("1"), None, None, None, None, 4),
            AllocatorTuningDecision::Skip(_)
        ));
        assert!(matches!(
            decide_glibc_allocator_tuning(false, Some("true"), None, None, None, None, 4),
            AllocatorTuningDecision::Skip(_)
        ));
        // 3. Explicit MALLOC_ARENA_MAX
        assert!(matches!(
            decide_glibc_allocator_tuning(false, None, Some("8"), None, None, None, 4),
            AllocatorTuningDecision::Skip(_)
        ));
        // 4. GLIBC_TUNABLES with glibc.malloc.arena_max
        assert!(matches!(
            decide_glibc_allocator_tuning(
                false,
                None,
                None,
                Some("glibc.malloc.arena_max=4:glibc.malloc.trim_threshold=131072"),
                None,
                None,
                4
            ),
            AllocatorTuningDecision::Skip(_)
        ));
        // 5. Alternative allocator via LD_PRELOAD or /proc/self/maps
        assert!(matches!(
            decide_glibc_allocator_tuning(
                false,
                None,
                None,
                None,
                Some("/usr/lib/x86_64-linux-gnu/libjemalloc.so.2"),
                None,
                4
            ),
            AllocatorTuningDecision::Skip(_)
        ));
        assert!(matches!(
            decide_glibc_allocator_tuning(
                false,
                None,
                None,
                None,
                None,
                Some("7f0000000000-7f0000010000 r-xp /usr/lib/libmimalloc.so.2"),
                4
            ),
            AllocatorTuningDecision::Skip(_)
        ));
        // 6. High vCPU host (> 8 vCPUs) or unknown (0) preserves system default
        assert!(matches!(
            decide_glibc_allocator_tuning(false, None, None, None, None, None, 9),
            AllocatorTuningDecision::Skip(_)
        ));
        assert!(matches!(
            decide_glibc_allocator_tuning(false, None, None, None, None, None, 16),
            AllocatorTuningDecision::Skip(_)
        ));
        assert!(matches!(
            decide_glibc_allocator_tuning(false, None, None, None, None, None, 0),
            AllocatorTuningDecision::Skip(_)
        ));
    }
}
