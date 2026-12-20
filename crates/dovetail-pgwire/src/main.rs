use std::sync::Arc;

use dovetail_common::parse_hex_key_32;
use dovetail_db::{Database, DatabaseOptions};
use dovetail_pgwire::{PgServerConfig, PgWireServer};

fn print_usage() {
    println!("DovetailDB PostgreSQL Wire Protocol v3.0 Adapter (dovetail-pgwire)");
    println!();
    println!("USAGE:");
    println!("  dovetail-pgwire <database.dtdb> [OPTIONS]");
    println!();
    println!("OPTIONS:");
    println!("  --host <ADDR>             Bind host address (default: 127.0.0.1)");
    println!("  --port <PORT>             TCP port (default: 5432)");
    println!("  --user <USER>             Username for auth (default: postgres)");
    println!("  --password <PASS>         Optional cleartext password (default: trust local)");
    println!("  --encryption-key <HEX64>  Optional 64-hex-char ChaCha20-Poly1305 AEAD key");
    println!("  --max-connections <N>     Maximum concurrent client sessions (default: 1024)");
    println!("  --read-only               Open database in shared read-only mode");
    println!("  --log-queries             Log incoming SQL queries and errors to stderr");
    println!("  -h, --help                Show this help message");
    println!();
    println!("EXAMPLES:");
    println!("  dovetail-pgwire app.dtdb --port 5432");
    println!("  psql -h 127.0.0.1 -p 5432 -U postgres -d dovetail");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print_usage();
        return;
    }

    let mut db_path: Option<String> = None;
    let mut cfg = PgServerConfig::default();
    let mut db_opts = DatabaseOptions::default();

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
            "--read-only" => {
                db_opts.read_only = true;
                cfg.read_only = true;
            }
            "--log-queries" => {
                cfg.log_queries = true;
            }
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
    println!("  Auth     : {} (user='{}')", auth_desc, user_disp);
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
