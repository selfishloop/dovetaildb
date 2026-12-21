use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::time::Instant;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions, QueryResult};
use dovetail_json::{DjbRef, JsonKeyDict};

fn format_value(val: &Value, dict: &JsonKeyDict) -> String {
    match val {
        Value::Null => "NULL".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int64(n) | Value::Timestamp(n) | Value::TimestampTz(n) => n.to_string(),
        Value::Float64(f) => format!("{:.4}", f),
        Value::Decimal(d) => d.to_string(),
        Value::Date(d) => dovetail_common::format_date_days(*d),
        Value::Time(t) => dovetail_common::format_time_micros(*t),
        Value::Uuid(u) => dovetail_common::format_uuid(u),
        Value::Text(s) => s.clone(),
        Value::Blob(b) => format!("<blob {}B>", b.len()),
        Value::Jsonb(b) | Value::Array(b) => DjbRef::new(b)
            .map(|d| d.to_owned_value(dict).to_json_string())
            .unwrap_or_else(|_| "<invalid djb>".into()),
    }
}

fn print_table(res: &QueryResult, dict: &JsonKeyDict) {
    if res.columns.is_empty() {
        return;
    }
    let formatted: Vec<Vec<String>> = res
        .rows
        .iter()
        .map(|r| r.iter().map(|v| format_value(v, dict)).collect())
        .collect();

    let mut widths: Vec<usize> = res.columns.iter().map(|c| c.len()).collect();
    for row in &formatted {
        for (i, cell) in row.iter().enumerate() {
            if cell.len() > widths[i] {
                widths[i] = cell.len();
            }
        }
    }

    let sep: String = widths
        .iter()
        .map(|w| format!("-{}-", "-".repeat(*w)))
        .collect::<Vec<_>>()
        .join("+");
    let sep = format!("+{}+", sep);

    println!("{}", sep);
    print!("|");
    for (i, col) in res.columns.iter().enumerate() {
        print!(" {:width$} |", col, width = widths[i]);
    }
    println!("\n{}", sep);

    for row in &formatted {
        print!("|");
        for (i, cell) in row.iter().enumerate() {
            print!(" {:width$} |", cell, width = widths[i]);
        }
        println!();
    }
    println!("{}", sep);
}

fn print_cli_help() {
    println!(
        "DovetailDB v{} — Embedded SQL + WAL/MVCC + Native JSONB Engine",
        env!("CARGO_PKG_VERSION")
    );
    println!();
    println!("USAGE:");
    println!("  dovetail-cli [OPTIONS] [database.dtdb]");
    println!();
    println!("OPTIONS:");
    println!("  -h, --help       Show this help message and exit");
    println!("  -V, --version    Show version information and exit");
    println!();
    println!("INTERACTIVE COMMANDS:");
    println!("  .help            Show interactive REPL commands");
    println!("  .tables          List all tables");
    println!("  .schema [tbl]    Show table schema");
    println!("  .checkpoint      Flush WAL to main database file");
    println!("  .quit / .exit    Exit the shell");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut db_path: Option<String> = None;
    for arg in &args {
        match arg.as_str() {
            "-h" | "--help" => {
                print_cli_help();
                return;
            }
            "-V" | "--version" => {
                println!("dovetail-cli {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            flag if flag.starts_with('-') => {
                eprintln!("Unknown option '{}'. Run with --help for usage.", flag);
                std::process::exit(2);
            }
            positional => {
                db_path = Some(positional.to_owned());
            }
        }
    }
    let db_path = db_path.as_deref().unwrap_or("dovetail.dtdb");

    let db = match Database::open(db_path, DatabaseOptions::default()) {
        Ok(d) => Arc::new(d),
        Err(e) => {
            eprintln!("Failed to open '{}': {}", db_path, e);
            std::process::exit(1);
        }
    };
    let mut conn = Connection::new(db.clone());

    println!(
        "DovetailDB v{} — Embedded SQL + WAL/MVCC + Native JSONB Engine",
        env!("CARGO_PKG_VERSION")
    );
    println!("Database: {} | Type '.help' for commands, '.quit' to exit.\n", db_path);

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut sql_buf = String::new();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else { break };
        let trimmed = line.trim();
        if sql_buf.is_empty() && trimmed.is_empty() {
            continue;
        }

        if sql_buf.is_empty() && trimmed.starts_with('.') {
            match trimmed {
                ".quit" | ".exit" => {
                    let _ = db.checkpoint();
                    break;
                }
                ".help" => {
                    println!("Commands:");
                    println!("  .tables           List all tables");
                    println!("  .schema <table>   Show table columns and types");
                    println!("  .checkpoint       Flush buffer pool and recycle WAL");
                    println!("  .stats            Display WAL statistics");
                    println!("  .quit             Checkpoint and exit");
                }
                ".tables" => {
                    for t in db.list_tables() {
                        println!("  {}", t);
                    }
                }
                ".checkpoint" => match db.checkpoint() {
                    Ok(()) => println!("Checkpoint complete."),
                    Err(e) => eprintln!("Checkpoint error: {}", e),
                },
                ".stats" => {
                    let s = db.wal_stats();
                    println!(
                        "WAL LSN={} flushed={} flushes={} merged={} bytes={}",
                        s.current_lsn,
                        s.flushed_lsn,
                        s.flushes_count,
                        s.batches_merged,
                        s.wal_bytes_written
                    );
                }
                cmd if cmd.starts_with(".schema ") => {
                    let name = cmd.trim_start_matches(".schema ").trim();
                    match db.table_schema(name) {
                        Some(schema) => {
                            println!("TABLE {} (pk={}):", schema.name, schema.columns[schema.primary_key_col].name);
                            for c in &schema.columns {
                                println!(
                                    "  {} {} {}",
                                    c.name,
                                    c.data_type,
                                    if c.nullable { "NULL" } else { "NOT NULL" }
                                );
                            }
                        }
                        None => eprintln!("Table '{}' not found.", name),
                    }
                }
                other => eprintln!("Unknown command '{}'. Type '.help'.", other),
            }
            let _ = stdout.flush();
            continue;
        }

        sql_buf.push_str(trimmed);
        sql_buf.push(' ');
        if !trimmed.ends_with(';') {
            continue;
        }

        let query = sql_buf.trim().trim_end_matches(';').to_owned();
        sql_buf.clear();
        if query.is_empty() {
            continue;
        }

        let t0 = Instant::now();
        match conn.execute_sql_batch(&query) {
            Ok(results) => {
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
                if results.is_empty() {
                    println!("OK (0.00 ms)\n");
                } else {
                    for res in &results {
                        if !res.columns.is_empty() {
                            print_table(res, db.json_dict());
                            println!("({} rows)\n", res.rows.len());
                        } else {
                            println!("OK ({} rows affected)\n", res.rows_affected);
                        }
                    }
                    println!("[{} statement(s), {:.2} ms]\n", results.len(), elapsed_ms);
                }
            }
            Err(e) => eprintln!("Error: {}\n", e),
        }
        let _ = stdout.flush();
    }
}
