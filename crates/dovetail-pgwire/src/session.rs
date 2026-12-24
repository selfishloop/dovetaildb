use std::collections::{HashMap, HashSet};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use dovetail_common::{DovetailError, QueryCancelGuard, Value};
use dovetail_db::{Connection, Database, PreparedStatement, QueryResult, SqlRowCursor};
use dovetail_sql::{parse_sql, split_sql_statements, Statement};

use crate::wire::{
    append_data_row, array_oid, command_tag_for, constant_time_eq, decode_pg_param,
    pg_type_info_for_datatype, pg_type_info_for_value, read_cstr, read_frontend_message,
    read_frontend_message_into, read_i16, read_i32, read_startup_packet, sqlstate_for_error,
    write_auth_cleartext, write_auth_ok, write_backend_key_data, write_bind_complete,
    write_close_complete, write_command_complete, write_empty_query_response,
    write_error_response, write_no_data, write_parameter_description, write_parameter_status,
    write_parse_complete, write_portal_suspended, write_ready_for_query, write_row_description,
    PgColumnDesc, StartupPacket, OID_FLOAT4, OID_INT2, OID_INT4, OID_INT8, OID_OID, OID_TEXT,
};
use crate::{CancelRegistry, ColOidRegistry, PgServerConfig};

/// Batch threshold for streaming `DataRow` frames straight to the socket (bypasses 8 KiB `BufWriter`
/// overhead while keeping idle per-connection memory at 0 B after stream completion).
const DATA_ROW_FLUSH_THRESHOLD: usize = 60 * 1024;
const ROW_BUF_RETAIN_CAP: usize = 8 * 1024;
const REQ_BUF_RETAIN_CAP: usize = 16 * 1024;

enum ParsedKind {
    Empty,
    SessionCompat(String),
    Dovetail(PreparedStatement, Option<String>),
}

struct StoredStatement {
    kind: ParsedKind,
    param_oids: Vec<i32>,
}

struct StoredPortal {
    kind: PortalKind,
    result_formats: Vec<i16>,
    /// Cached execution result + cursor for `max_rows > 0` (`PortalSuspended`) streaming.
    cached: Option<PortalCursor>,
}

enum PortalKind {
    Empty,
    SessionCompat(String),
    Dovetail {
        prepared: PreparedStatement,
        params: Vec<Value>,
        ddl_sql: Option<String>,
    },
}

enum PortalSource {
    Streaming {
        cursor: SqlRowCursor,
        peeked: Option<Vec<Value>>,
        rows_sent: usize,
        stmt: Option<Statement>,
        done: bool,
    },
    Materialized {
        rows: Vec<Vec<Value>>,
        next_idx: usize,
        command_tag: String,
    },
}

struct PortalCursor {
    cols: Vec<PgColumnDesc>,
    source: PortalSource,
}

enum CompatOutcome {
    Query(QueryResult, String),
    Command(String),
}

struct ActiveConnGuard(Arc<AtomicUsize>);
impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct CancelRegGuard {
    cancels: CancelRegistry,
    key: (i32, i32),
}
impl Drop for CancelRegGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.cancels.lock() {
            map.remove(&self.key);
        }
    }
}

/// Runs a single PostgreSQL Wire Protocol v3.0 TCP client session until `Terminate ('X')` or EOF.
pub fn handle_client(
    stream: TcpStream,
    db: Arc<Database>,
    config: Arc<PgServerConfig>,
    conn_id: i32,
    active_conns: Arc<AtomicUsize>,
    cancels: CancelRegistry,
    col_oids: ColOidRegistry,
) {
    let _ = stream.set_nodelay(true);
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    handle_client_io(
        BufReader::new(read_stream),
        BufWriter::new(stream),
        db,
        config,
        conn_id,
        active_conns,
        cancels,
        col_oids,
    );
}

/// Runs a single PostgreSQL Wire Protocol v3.0 Unix Domain Socket client session (Linux/Unix).
#[cfg(unix)]
pub fn handle_unix_client(
    stream: std::os::unix::net::UnixStream,
    db: Arc<Database>,
    config: Arc<PgServerConfig>,
    conn_id: i32,
    active_conns: Arc<AtomicUsize>,
    cancels: CancelRegistry,
    col_oids: ColOidRegistry,
) {
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    handle_client_io(
        BufReader::new(read_stream),
        BufWriter::new(stream),
        db,
        config,
        conn_id,
        active_conns,
        cancels,
        col_oids,
    );
}

/// Transport-agnostic PG Wire v3.0 session loop supporting both TCP and Unix Domain Sockets.
#[allow(clippy::too_many_arguments)]
pub fn handle_client_io<R: Read, W: Write>(
    mut reader: BufReader<R>,
    mut writer: BufWriter<W>,
    db: Arc<Database>,
    config: Arc<PgServerConfig>,
    conn_id: i32,
    active_conns: Arc<AtomicUsize>,
    cancels: CancelRegistry,
    col_oids: ColOidRegistry,
) {

    // 1. Startup Handshake (loop to allow SSLRequest / GSSENCRequest / CancelRequest before StartupMessage)
    let startup_params = loop {
        match read_startup_packet(&mut reader) {
            Ok(Some(StartupPacket::SslRequest)) | Ok(Some(StartupPacket::GssEncRequest)) => {
                // Local TCP adapter does not wrap TLS; decline cleanly so clients proceed plaintext.
                if writer.write_all(b"N").is_err() || writer.flush().is_err() {
                    return;
                }
            }
            Ok(Some(StartupPacket::CancelRequest { pid, secret })) => {
                if let Ok(map) = cancels.lock() {
                    if let Some(flag) = map.get(&(pid, secret)) {
                        flag.store(true, Ordering::Release);
                    }
                }
                return;
            }
            Ok(None) | Err(_) => return,
            Ok(Some(StartupPacket::Startup { params })) => break params,
        }
    };

    // Enforce max_connections cleanly (CancelRequest above is never blocked by this limit!)
    let prev = active_conns.fetch_add(1, Ordering::AcqRel);
    let _active_guard = ActiveConnGuard(active_conns.clone());
    if prev >= config.max_connections {
        let _ = write_error_response(&mut writer, "53300", "sorry, too many clients already");
        let _ = writer.flush();
        return;
    }

    let ro_str = if config.read_only { "on" } else { "off" };
    let mut gucs: HashMap<String, String> = HashMap::new();
    gucs.insert("server_version".into(), config.server_version.clone());
    gucs.insert("server_version_num".into(), "150000".into());
    gucs.insert("server_encoding".into(), "UTF8".into());
    gucs.insert("client_encoding".into(), "UTF8".into());
    gucs.insert("datestyle".into(), "ISO, MDY".into());
    gucs.insert("timezone".into(), "UTC".into());
    gucs.insert("integer_datetimes".into(), "on".into());
    gucs.insert("standard_conforming_strings".into(), "on".into());
    gucs.insert("is_superuser".into(), "on".into());
    gucs.insert("transaction_isolation".into(), "repeatable read".into());
    gucs.insert("default_transaction_isolation".into(), "repeatable read".into());
    gucs.insert("transaction_read_only".into(), ro_str.into());
    gucs.insert("default_transaction_read_only".into(), ro_str.into());
    gucs.insert("search_path".into(), "\"$user\", public".into());
    gucs.insert("max_identifier_length".into(), "63".into());
    gucs.insert("max_index_keys".into(), "32".into());
    gucs.insert("bytea_output".into(), "hex".into());
    gucs.insert("lc_collate".into(), "C.UTF-8".into());
    gucs.insert("lc_ctype".into(), "C.UTF-8".into());
    gucs.insert("extra_float_digits".into(), "1".into());
    gucs.insert("application_name".into(), String::new());

    let mut client_user = config.username.clone();
    for (k, v) in startup_params {
        let kl = k.to_ascii_lowercase();
        if kl == "user" {
            client_user = v.clone();
        }
        gucs.insert(kl, v);
    }
    gucs.insert("session_authorization".into(), client_user.clone());

    // 2. Authentication (verify username in BOTH trust and password modes + constant-time pw check)
    if let Some(ref expected_pw) = config.password {
        if write_auth_cleartext(&mut writer).is_err() || writer.flush().is_err() {
            return;
        }
        match read_frontend_message(&mut reader) {
            Ok(Some((b'p', body))) => {
                let mut pos = 0usize;
                let provided = read_cstr(&body, &mut pos).unwrap_or_default();
                let pw_ok = constant_time_eq(provided.as_bytes(), expected_pw.as_bytes());
                if !pw_ok || client_user != config.username {
                    let _ = write_error_response(
                        &mut writer,
                        "28P01",
                        "password authentication failed",
                    );
                    let _ = writer.flush();
                    return;
                }
            }
            _ => return,
        }
    } else if client_user != config.username {
        let _ = write_error_response(
            &mut writer,
            "28000",
            &format!("role \"{}\" does not exist", client_user),
        );
        let _ = writer.flush();
        return;
    }

    if write_auth_ok(&mut writer).is_err() {
        return;
    }

    // 3. Initial ParameterStatus messages expected by libpq / JDBC / psycopg / node-postgres
    let initial_params = [
        ("server_version", config.server_version.as_str()),
        ("server_encoding", "UTF8"),
        ("client_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("TimeZone", "UTC"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
        ("is_superuser", "on"),
        ("session_authorization", client_user.as_str()),
    ];
    for (k, v) in initial_params {
        if write_parameter_status(&mut writer, k, v).is_err() {
            return;
        }
    }
    let backend_secret = conn_id.wrapping_mul(2654435761u32 as i32) ^ 0x5A3C_19E7;
    let cancel_flag = Arc::new(AtomicBool::new(false));
    if let Ok(mut map) = cancels.lock() {
        map.insert((conn_id, backend_secret), cancel_flag.clone());
    }
    let _cancel_guard = CancelRegGuard {
        cancels: cancels.clone(),
        key: (conn_id, backend_secret),
    };

    if write_backend_key_data(&mut writer, conn_id, backend_secret).is_err()
        || write_ready_for_query(&mut writer, b'I').is_err()
        || writer.flush().is_err()
    {
        return;
    }

    // 4. Stateful Session Loop
    let mut session = PgSession {
        portals: HashMap::new(),
        statements: HashMap::new(),
        db: db.clone(),
        conn: Connection::new(db),
        gucs,
        in_failed_txn: false,
        skip_until_sync: false,
        log_queries: config.log_queries,
        conn_id,
        cancel_flag,
        col_oids,
        active_conns,
        cancels,
        row_buf: Vec::new(),
    };

    let mut req_buf: Vec<u8> = Vec::with_capacity(256);
    loop {
        let tag = match read_frontend_message_into(&mut reader, &mut req_buf) {
            Ok(Some(t)) => t,
            Ok(None) | Err(_) => break,
        };
        if tag == b'X' {
            break; // Terminate
        }

        // PostgreSQL src/backend/tcop/postgres.c (`ignore_till_sync`):
        // After any Extended Query error, discard ALL subsequent messages (including 'Q' and 'H')
        // until Sync ('S') arrives; ErrorResponse is already flushed immediately when emitted.
        if session.skip_until_sync && tag != b'S' {
            if req_buf.capacity() > REQ_BUF_RETAIN_CAP {
                req_buf = Vec::with_capacity(256);
            }
            continue;
        }

        let io_res = match tag {
            b'Q' => session.handle_simple_query(&req_buf, &mut writer),
            b'P' => session.handle_parse(&req_buf, &mut writer),
            b'B' => session.handle_bind(&req_buf, &mut writer),
            b'D' => session.handle_describe(&req_buf, &mut writer),
            b'E' => session.handle_execute(&req_buf, &mut writer),
            b'C' => session.handle_close(&req_buf, &mut writer),
            b'H' => writer.flush(),
            b'S' => {
                session.skip_until_sync = false;
                write_ready_for_query(&mut writer, session.txn_indicator())
                    .and_then(|_| writer.flush())
            }
            _ => {
                let _ = write_error_response(
                    &mut writer,
                    "08P01",
                    &format!("Unsupported PostgreSQL message tag '{}'", tag as char),
                );
                writer.flush()
            }
        };
        if req_buf.capacity() > REQ_BUF_RETAIN_CAP {
            req_buf = Vec::with_capacity(256);
        }
        if io_res.is_err() {
            break;
        }
    }
}

struct PgSession {
    // Declared BEFORE `conn` so open streaming cursors drop and release snapshots before rollback!
    portals: HashMap<String, StoredPortal>,
    statements: HashMap<String, StoredStatement>,
    db: Arc<Database>,
    conn: Connection,
    gucs: HashMap<String, String>,
    in_failed_txn: bool,
    skip_until_sync: bool,
    log_queries: bool,
    conn_id: i32,
    cancel_flag: Arc<AtomicBool>,
    col_oids: ColOidRegistry,
    active_conns: Arc<AtomicUsize>,
    cancels: CancelRegistry,
    row_buf: Vec<u8>,
}

impl PgSession {
    #[inline]
    fn flush_row_buf<W: Write>(&mut self, writer: &mut W, release_large: bool) -> io::Result<()> {
        if !self.row_buf.is_empty() {
            writer.write_all(&self.row_buf)?;
            self.row_buf.clear();
        }
        if release_large && self.row_buf.capacity() > ROW_BUF_RETAIN_CAP {
            self.row_buf = Vec::new();
        }
        Ok(())
    }
    fn txn_indicator(&self) -> u8 {
        if self.in_failed_txn {
            b'E'
        } else if self.conn.in_transaction() {
            b'T'
        } else {
            b'I'
        }
    }

    fn is_recovery_cmd(sql: &str) -> bool {
        let up = sql.trim_start().to_ascii_uppercase();
        up.starts_with("ROLLBACK")
            || up.starts_with("ABORT")
            || up.starts_with("COMMIT")
            || up.starts_with("END")
    }

    /// Handles PostgreSQL client/driver compatibility statements (`SET`, `RESET`, `SHOW <guc>`, `DEALLOCATE`, `DISCARD`).
    /// Returns `None` if the SQL should be routed directly to DovetailDB's SQL engine.
    fn try_exec_session_compat<W: Write>(
        &mut self,
        raw_sql: &str,
        writer: &mut W,
    ) -> io::Result<Option<CompatOutcome>> {
        let trimmed = raw_sql.trim();
        let mut words = trimmed.split_whitespace();
        let Some(first) = words.next() else {
            return Ok(None);
        };
        let first_up = first.to_ascii_uppercase();
        match first_up.as_str() {
            "SET" => {
                // `SET [SESSION|LOCAL] <name> [= | TO] <value>` or `SET TIME ZONE <val>` or `SET NAMES <val>`
                let rest = trimmed[first.len()..].trim();
                let rest = if let Some(r) = strip_leading_kw(rest, "SESSION") {
                    r
                } else if let Some(r) = strip_leading_kw(rest, "LOCAL") {
                    r
                } else {
                    rest
                };
                if let Some(tz) = strip_leading_kw(rest, "TIME ZONE") {
                    let val = unquote_guc(tz);
                    self.gucs.insert("timezone".into(), val.clone());
                    write_parameter_status(writer, "TimeZone", &val)?;
                } else if let Some(enc) = strip_leading_kw(rest, "NAMES") {
                    let val = unquote_guc(enc);
                    self.gucs.insert("client_encoding".into(), val.clone());
                    write_parameter_status(writer, "client_encoding", &val)?;
                } else if let Some(tx) = strip_leading_kw(rest, "TRANSACTION") {
                    let tx_up = tx.to_ascii_uppercase();
                    if tx_up.contains("READ ONLY") {
                        self.gucs.insert("transaction_read_only".into(), "on".into());
                    } else if tx_up.contains("READ WRITE") {
                        self.gucs.insert("transaction_read_only".into(), "off".into());
                    }
                    if let Some(pos) = tx_up.find("ISOLATION LEVEL") {
                        let lvl = tx[pos + "ISOLATION LEVEL".len()..]
                            .trim()
                            .trim_end_matches(';')
                            .to_ascii_lowercase();
                        if !lvl.is_empty() {
                            self.gucs.insert("transaction_isolation".into(), lvl);
                        }
                    }
                } else if let Some(ch) = strip_leading_kw(rest, "CHARACTERISTICS") {
                    let ch_up = ch.to_ascii_uppercase();
                    if ch_up.contains("READ ONLY") {
                        self.gucs.insert("transaction_read_only".into(), "on".into());
                        self.gucs.insert("default_transaction_read_only".into(), "on".into());
                    } else if ch_up.contains("READ WRITE") {
                        self.gucs.insert("transaction_read_only".into(), "off".into());
                        self.gucs.insert("default_transaction_read_only".into(), "off".into());
                    }
                    if let Some(pos) = ch_up.find("ISOLATION LEVEL") {
                        let lvl = ch[pos + "ISOLATION LEVEL".len()..]
                            .trim()
                            .trim_end_matches(';')
                            .to_ascii_lowercase();
                        if !lvl.is_empty() {
                            self.gucs.insert("transaction_isolation".into(), lvl.clone());
                            self.gucs.insert("default_transaction_isolation".into(), lvl);
                        }
                    }
                } else if let Some(eq_pos) = rest.find('=') {
                    let k = rest[..eq_pos].trim().to_ascii_lowercase();
                    let v = unquote_guc(&rest[eq_pos + 1..]);
                    self.gucs.insert(k.clone(), v.clone());
                    if let Some(canon) = canonical_param_status_name(&k) {
                        write_parameter_status(writer, canon, &v)?;
                    }
                } else {
                    let parts: Vec<&str> = rest.splitn(3, char::is_whitespace).collect();
                    if parts.len() >= 3 && parts[1].eq_ignore_ascii_case("TO") {
                        let k = parts[0].trim().to_ascii_lowercase();
                        let v = unquote_guc(parts[2]);
                        self.gucs.insert(k.clone(), v.clone());
                        if let Some(canon) = canonical_param_status_name(&k) {
                            write_parameter_status(writer, canon, &v)?;
                        }
                    }
                }
                Ok(Some(CompatOutcome::Command("SET".into())))
            }
            "RESET" => Ok(Some(CompatOutcome::Command("RESET".into()))),
            "DEALLOCATE" => {
                let target = trimmed[first.len()..].trim();
                if target.eq_ignore_ascii_case("ALL") {
                    self.statements.clear();
                } else {
                    let raw_name = target
                        .strip_prefix("PREPARE")
                        .or_else(|| target.strip_prefix("prepare"))
                        .unwrap_or(target)
                        .trim();
                    let name = raw_name.trim_matches('"');
                    self.statements.remove(name);
                }
                Ok(Some(CompatOutcome::Command("DEALLOCATE".into())))
            }
            "DISCARD" => {
                self.statements.clear();
                self.portals.clear();
                Ok(Some(CompatOutcome::Command("DISCARD ALL".into())))
            }
            "SHOW" => {
                let arg = trimmed[first.len()..].trim();
                let arg_up = arg.to_ascii_uppercase();
                // Keep DovetailDB's own `SHOW TABLES | VIEWS | INDEXES | TRIGGERS` routed to the engine!
                if arg_up == "TABLES"
                    || arg_up == "VIEWS"
                    || arg_up == "TRIGGERS"
                    || arg_up == "INDEXES"
                    || arg_up.starts_with("INDEXES ")
                    || arg_up.starts_with("INDEX ")
                {
                    return Ok(None);
                }
                if arg_up.trim_end_matches(';').trim() == "DOVETAIL_PGWIRE_STATS" {
                    let active_s = self.active_conns.load(Ordering::Acquire) as i64;
                    let cancel_reg = self
                        .cancels
                        .lock()
                        .map(|m| m.len() as i64)
                        .unwrap_or(0);
                    return Ok(Some(CompatOutcome::Query(
                        QueryResult {
                            columns: vec!["metric".into(), "value".into()],
                            rows: vec![
                                vec![Value::Text("active_sessions".into()), Value::Int64(active_s)],
                                vec![Value::Text("cancel_registry_size".into()), Value::Int64(cancel_reg)],
                            ],
                            rows_affected: 0,
                        },
                        "SELECT 2".into(),
                    )));
                }
                if arg_up == "ALL" {
                    let mut keys: Vec<_> = self.gucs.keys().cloned().collect();
                    keys.sort();
                    let rows = keys
                        .into_iter()
                        .map(|k| {
                            let v = self.gucs.get(&k).cloned().unwrap_or_default();
                            vec![Value::Text(k), Value::Text(v)]
                        })
                        .collect::<Vec<_>>();
                    let cnt = rows.len();
                    return Ok(Some(CompatOutcome::Query(
                        QueryResult {
                            columns: vec!["name".into(), "setting".into()],
                            rows,
                            rows_affected: 0,
                        },
                        format!("SELECT {}", cnt),
                    )));
                }
                let raw_key = arg.trim_end_matches(';').trim().to_ascii_lowercase();
                let norm_key = match raw_key.as_str() {
                    "transaction isolation level" => "transaction_isolation".to_owned(),
                    "transaction read only" => "transaction_read_only".to_owned(),
                    "time zone" => "timezone".to_owned(),
                    other => other.replace(' ', "_"),
                };
                let val = self
                    .gucs
                    .get(&norm_key)
                    .or_else(|| self.gucs.get(&raw_key))
                    .cloned()
                    .unwrap_or_default();
                Ok(Some(CompatOutcome::Query(
                    QueryResult {
                        columns: vec![norm_key],
                        rows: vec![vec![Value::Text(val)]],
                        rows_affected: 0,
                    },
                    "SELECT 1".into(),
                )))
            }
            _ => Ok(None),
        }
    }

    fn is_session_compat_sql(raw_sql: &str) -> bool {
        let trimmed = raw_sql.trim();
        let Some(first) = trimmed.split_whitespace().next() else {
            return false;
        };
        let up = first.to_ascii_uppercase();
        if matches!(up.as_str(), "SET" | "RESET" | "DEALLOCATE" | "DISCARD") {
            return true;
        }
        if up == "SHOW" {
            let arg_up = trimmed[first.len()..].trim().to_ascii_uppercase();
            return !(arg_up == "TABLES"
                || arg_up == "VIEWS"
                || arg_up == "TRIGGERS"
                || arg_up == "INDEXES"
                || arg_up.starts_with("INDEXES ")
                || arg_up.starts_with("INDEX "));
        }
        false
    }

    fn handle_simple_query<W: Write>(&mut self, body: &[u8], writer: &mut W) -> io::Result<()> {
        let mut pos = 0usize;
        let query_sql = read_cstr(body, &mut pos)?;
        if self.log_queries {
            eprintln!("[pgwire #{}] Q: {}", self.conn_id, query_sql.trim());
        }
        let stmts = split_sql_statements(&query_sql);
        if stmts.is_empty() {
            write_empty_query_response(writer)?;
            write_ready_for_query(writer, self.txn_indicator())?;
            return writer.flush();
        }

        for raw in stmts {
            if self.in_failed_txn {
                if Self::is_recovery_cmd(raw) {
                    if let Ok(stmt) = parse_sql(raw) {
                        let res = if matches!(stmt, Statement::Commit) {
                            // PostgreSQL spec: COMMIT/END in an aborted transaction rolls it back!
                            self.portals.clear();
                            self.conn.rollback().map(|_| QueryResult::empty(0))
                        } else {
                            if matches!(stmt, Statement::Rollback) {
                                self.portals.clear();
                            }
                            self.conn.execute_stmt(&stmt, &[])
                        };
                        match res {
                            Ok(_) => {
                                self.in_failed_txn = false;
                                write_command_complete(writer, "ROLLBACK")?;
                                continue;
                            }
                            Err(e) => {
                                write_error_response(writer, sqlstate_for_error(&e), &e.to_string())?;
                                break;
                            }
                        }
                    }
                }
                write_error_response(
                    writer,
                    "25P02",
                    "current transaction is aborted, commands ignored until end of transaction block",
                )?;
                break;
            }

            if let Some(compat) = self.try_exec_session_compat(raw, writer)? {
                match compat {
                    CompatOutcome::Command(tag) => write_command_complete(writer, &tag)?,
                    CompatOutcome::Query(res, tag) => {
                        let cols = build_column_descs(&res, None, &[]);
                        write_row_description(writer, &cols)?;
                        self.row_buf.clear();
                        for row in &res.rows {
                            append_data_row(&mut self.row_buf, row.iter().map(Value::as_ref), &cols, self.db.json_dict());
                            if self.row_buf.len() >= DATA_ROW_FLUSH_THRESHOLD {
                                writer.write_all(&self.row_buf)?;
                                self.row_buf.clear();
                            }
                        }
                        self.flush_row_buf(writer, true)?;
                        write_command_complete(writer, &tag)?;
                    }
                }
                continue;
            }

            // Single-parse execution + cooperative CancelRequest guard!
            let prep = match self.conn.prepare(raw) {
                Ok(p) => p,
                Err(e) => {
                    if self.conn.in_transaction() {
                        self.in_failed_txn = true;
                    }
                    write_error_response(writer, sqlstate_for_error(&e), &e.to_string())?;
                    break;
                }
            };
            let is_txn_end = matches!(prep.stmt, Statement::Commit | Statement::Rollback);
            if is_txn_end {
                self.portals.clear();
            }

            self.cancel_flag.store(false, Ordering::Relaxed);
            let _cancel_guard = QueryCancelGuard::enter(self.cancel_flag.clone());

            match self.conn.open_prepared_cursor(&prep, &[]) {
                Ok(mut cur) => {
                    let mut row_count = 0usize;
                    if !cur.columns().is_empty() {
                        let first_row = match cur.next_row() {
                            Ok(r) => r,
                            Err(e) => {
                                if self.conn.in_transaction() {
                                    self.in_failed_txn = true;
                                }
                                write_error_response(writer, sqlstate_for_error(&e), &e.to_string())?;
                                break;
                            }
                        };
                        let cols = build_column_descs_streaming(
                            &self.db,
                            &self.col_oids,
                            cur.columns(),
                            first_row.as_deref(),
                            Some(&prep.stmt),
                            &[],
                        );
                        write_row_description(writer, &cols)?;
                        self.row_buf.clear();
                        if let Some(r0) = first_row {
                            append_data_row(&mut self.row_buf, r0.iter().map(Value::as_ref), &cols, self.db.json_dict());
                            row_count += 1;
                            if self.row_buf.len() >= DATA_ROW_FLUSH_THRESHOLD {
                                writer.write_all(&self.row_buf)?;
                                self.row_buf.clear();
                            }
                        }
                        let mut stream_err = None;
                        loop {
                            if self.cancel_flag.load(Ordering::Relaxed) {
                                stream_err = Some(DovetailError::QueryCanceled);
                                break;
                            }
                            let (row_buf, dict) = (&mut self.row_buf, self.db.json_dict());
                            match cur.visit_rows(|row| append_data_row(row_buf, row.iter().copied(), &cols, dict)) {
                                Ok(rows) if rows > 0 => {
                                    row_count += rows;
                                    if self.row_buf.len() >= DATA_ROW_FLUSH_THRESHOLD {
                                        writer.write_all(&self.row_buf)?;
                                        self.row_buf.clear();
                                    }
                                }
                                Ok(_) => break,
                                Err(e) => {
                                    stream_err = Some(e);
                                    break;
                                }
                            }
                        }
                        self.flush_row_buf(writer, true)?;
                        if let Some(e) = stream_err {
                            if self.conn.in_transaction() {
                                self.in_failed_txn = true;
                            }
                            write_error_response(writer, sqlstate_for_error(&e), &e.to_string())?;
                            break;
                        }
                    }
                    record_ddl_col_oids(&self.db, &self.col_oids, raw, &prep.stmt);
                    let tag = command_tag_for(Some(&prep.stmt), row_count, cur.rows_affected());
                    write_command_complete(writer, &tag)?;
                }
                Err(e) => {
                    if self.conn.in_transaction() {
                        self.in_failed_txn = true;
                    }
                    write_error_response(writer, sqlstate_for_error(&e), &e.to_string())?;
                    break;
                }
            }
        }

        write_ready_for_query(writer, self.txn_indicator())?;
        writer.flush()
    }

    // ========================================================================
    // Extended Query Protocol: Parse / Bind / Describe / Execute / Close
    // ========================================================================

    fn handle_parse<W: Write>(&mut self, body: &[u8], writer: &mut W) -> io::Result<()> {
        let mut pos = 0usize;
        let stmt_name = read_cstr(body, &mut pos)?;
        let query = read_cstr(body, &mut pos)?;
        if self.log_queries {
            eprintln!("[pgwire #{}] P({}): {}", self.conn_id, stmt_name, query.trim());
        }
        let num_param_types = read_i16(body, &mut pos)?.max(0) as usize;
        let mut param_oids = Vec::with_capacity(num_param_types);
        for _ in 0..num_param_types {
            param_oids.push(read_i32(body, &mut pos)?);
        }

        // PostgreSQL spec: named prepared statements cannot be silently overwritten (42P05)
        if !stmt_name.is_empty() && self.statements.contains_key(&stmt_name) {
            self.fail_extended_sqlstate(
                writer,
                "42P05",
                &format!("prepared statement \"{}\" already exists", stmt_name),
            )?;
            return Ok(());
        }

        let slices = split_sql_statements(&query);
        let kind = if slices.is_empty() {
            ParsedKind::Empty
        } else if slices.len() == 1 && Self::is_session_compat_sql(slices[0]) {
            ParsedKind::SessionCompat(slices[0].to_owned())
        } else {
            match self.conn.prepare(&query) {
                Ok(prep) => {
                    if let Err(e) = validate_parsed_tables(&self.db, &prep.stmt) {
                        self.fail_extended_query(writer, &e)?;
                        return Ok(());
                    }
                    // Infer parameter count & missing OIDs from `$N` AST usage (SELECT/INSERT/UPDATE/DELETE)
                    let max_p = count_max_param(&prep.stmt);
                    if param_oids.len() < max_p {
                        param_oids.resize(max_p, 0);
                    }
                    infer_param_oids(&self.db, &self.col_oids, &prep.stmt, &mut param_oids);
                    for oid in &mut param_oids {
                        if *oid == 0 {
                            *oid = OID_TEXT;
                        }
                    }
                    let ddl_sql = if matches!(
                        prep.stmt,
                        Statement::CreateTable(_) | Statement::DropTable { .. }
                    ) {
                        Some(query.clone())
                    } else {
                        None
                    };
                    ParsedKind::Dovetail(prep, ddl_sql)
                }
                Err(e) => {
                    self.fail_extended_query(writer, &e)?;
                    return Ok(());
                }
            }
        };

        self.statements
            .insert(stmt_name, StoredStatement { kind, param_oids });
        write_parse_complete(writer)
    }

    fn handle_bind<W: Write>(&mut self, body: &[u8], writer: &mut W) -> io::Result<()> {
        let mut pos = 0usize;
        let portal_name = read_cstr(body, &mut pos)?;
        let stmt_name = read_cstr(body, &mut pos)?;

        let num_param_fmts = read_i16(body, &mut pos)?.max(0) as usize;
        let mut param_fmts = Vec::with_capacity(num_param_fmts);
        for _ in 0..num_param_fmts {
            param_fmts.push(read_i16(body, &mut pos)?);
        }

        let num_params = read_i16(body, &mut pos)?.max(0) as usize;
        let mut raw_params: Vec<Option<Vec<u8>>> = Vec::with_capacity(num_params);
        for _ in 0..num_params {
            let len = read_i32(body, &mut pos)?;
            if len < 0 {
                raw_params.push(None);
            } else {
                let ulen = len as usize;
                if pos + ulen > body.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Truncated PG Bind parameter",
                    ));
                }
                raw_params.push(Some(body[pos..pos + ulen].to_vec()));
                pos += ulen;
            }
        }

        let num_res_fmts = read_i16(body, &mut pos)?.max(0) as usize;
        let mut result_formats = Vec::with_capacity(num_res_fmts);
        for _ in 0..num_res_fmts {
            result_formats.push(read_i16(body, &mut pos)?);
        }

        let Some(stored) = self.statements.get(&stmt_name) else {
            self.fail_extended_sqlstate(
                writer,
                "26000",
                &format!("prepared statement \"{}\" does not exist", stmt_name),
            )?;
            return Ok(());
        };

        let portal_kind = match &stored.kind {
            ParsedKind::Empty => PortalKind::Empty,
            ParsedKind::SessionCompat(s) => PortalKind::SessionCompat(s.clone()),
            ParsedKind::Dovetail(prep, ddl_sql) => {
                if raw_params.len() != stored.param_oids.len() {
                    self.fail_extended_sqlstate(
                        writer,
                        "08P01",
                        &format!(
                            "bind message supplies {} parameters, but prepared statement \"{}\" requires {}",
                            raw_params.len(),
                            stmt_name,
                            stored.param_oids.len()
                        ),
                    )?;
                    return Ok(());
                }
                let mut decoded = Vec::with_capacity(raw_params.len());
                for (i, raw_opt) in raw_params.into_iter().enumerate() {
                    match raw_opt {
                        None => decoded.push(Value::Null),
                        Some(raw) => {
                            let fmt = if param_fmts.is_empty() {
                                0
                            } else if param_fmts.len() == 1 {
                                param_fmts[0]
                            } else {
                                *param_fmts.get(i).unwrap_or(&0)
                            };
                            let oid = *stored.param_oids.get(i).unwrap_or(&0);
                            match decode_pg_param(&raw, fmt, oid, self.db.json_dict()) {
                                Ok(v) => decoded.push(v),
                                Err(e) => {
                                    self.fail_extended_query(writer, &e)?;
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
                PortalKind::Dovetail {
                    prepared: prep.clone(),
                    params: decoded,
                    ddl_sql: ddl_sql.clone(),
                }
            }
        };

        self.portals.insert(
            portal_name,
            StoredPortal {
                kind: portal_kind,
                result_formats,
                cached: None,
            },
        );
        write_bind_complete(writer)
    }

    fn handle_describe<W: Write>(&mut self, body: &[u8], writer: &mut W) -> io::Result<()> {
        if body.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Empty PG Describe message",
            ));
        }
        let target_type = body[0];
        let mut pos = 1usize;
        let name = read_cstr(body, &mut pos)?;

        match target_type {
            b'S' => {
                let Some(stored) = self.statements.get(&name) else {
                    self.fail_extended_sqlstate(
                        writer,
                        "26000",
                        &format!("prepared statement \"{}\" does not exist", name),
                    )?;
                    return Ok(());
                };
                write_parameter_description(writer, &stored.param_oids)?;
                match &stored.kind {
                    ParsedKind::Dovetail(prep, _) => {
                        if let Some(cols) =
                            infer_statement_columns(&self.db, &self.col_oids, &prep.stmt, &[])
                        {
                            write_row_description(writer, &cols)?;
                        } else {
                            write_no_data(writer)?;
                        }
                    }
                    ParsedKind::SessionCompat(s) if s.trim_start().to_ascii_uppercase().starts_with("SHOW") => {
                        let arg = s.trim()[4..].trim().trim_end_matches(';').trim();
                        if arg.eq_ignore_ascii_case("ALL") {
                            write_row_description(
                                writer,
                                &[
                                    PgColumnDesc {
                                        name: "name".into(),
                                        type_oid: OID_TEXT,
                                        type_size: -1,
                                        format_code: 0,
                                    },
                                    PgColumnDesc {
                                        name: "setting".into(),
                                        type_oid: OID_TEXT,
                                        type_size: -1,
                                        format_code: 0,
                                    },
                                ],
                            )?;
                        } else {
                            let col = PgColumnDesc {
                                name: arg.to_ascii_lowercase(),
                                type_oid: OID_TEXT,
                                type_size: -1,
                                format_code: 0,
                            };
                            write_row_description(writer, &[col])?;
                        }
                    }
                    _ => write_no_data(writer)?,
                }
                Ok(())
            }
            b'P' => {
                let Some(mut portal) = self.portals.remove(&name) else {
                    self.fail_extended_sqlstate(
                        writer,
                        "34000",
                        &format!("portal \"{}\" does not exist", name),
                    )?;
                    return Ok(());
                };
                // For read-only portals (SELECT/SHOW/DESCRIBE/PRAGMA/EXPLAIN), populate the cursor
                // once here so `RowDescription` matches `DataRow` 100% accurately (essential for
                // JDBC/DBeaver queries like `SELECT c.oid, c.* FROM pg_catalog.pg_class c`).
                if portal.cached.is_none() && !self.in_failed_txn {
                    match &portal.kind {
                        PortalKind::Dovetail { prepared, params, .. }
                            if is_read_only_stmt(&prepared.stmt) =>
                        {
                            self.cancel_flag.store(false, Ordering::Relaxed);
                            let _cancel_guard = QueryCancelGuard::enter(self.cancel_flag.clone());
                            match self.conn.open_prepared_cursor(prepared, params) {
                                Ok(mut cur) => {
                                    let first_row = match cur.next_row() {
                                        Ok(r) => r,
                                        Err(e) => {
                                            self.fail_extended_query(writer, &e)?;
                                            self.portals.insert(name, portal);
                                            return Ok(());
                                        }
                                    };
                                    let cols = build_column_descs_streaming(
                                        &self.db,
                                        &self.col_oids,
                                        cur.columns(),
                                        first_row.as_deref(),
                                        Some(&prepared.stmt),
                                        &portal.result_formats,
                                    );
                                    let done = first_row.is_none();
                                    portal.cached = Some(PortalCursor {
                                        cols,
                                        source: PortalSource::Streaming {
                                            cursor: cur,
                                            peeked: first_row,
                                            rows_sent: 0,
                                            stmt: Some(prepared.stmt.clone()),
                                            done,
                                        },
                                    });
                                }
                                Err(e) => {
                                    self.fail_extended_query(writer, &e)?;
                                    self.portals.insert(name, portal);
                                    return Ok(());
                                }
                            }
                        }
                        PortalKind::SessionCompat(raw)
                            if raw.trim_start().to_ascii_uppercase().starts_with("SHOW") =>
                        {
                            if let Some(CompatOutcome::Query(res, tag)) =
                                self.try_exec_session_compat(raw, writer)?
                            {
                                let cols = build_column_descs(&res, None, &portal.result_formats);
                                portal.cached = Some(PortalCursor {
                                    cols,
                                    source: PortalSource::Materialized {
                                        rows: res.rows,
                                        next_idx: 0,
                                        command_tag: tag,
                                    },
                                });
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(ref cur) = portal.cached {
                    if !cur.cols.is_empty() {
                        write_row_description(writer, &cur.cols)?;
                    } else {
                        write_no_data(writer)?;
                    }
                    self.portals.insert(name, portal);
                    return Ok(());
                }
                match &portal.kind {
                    PortalKind::Dovetail { prepared, .. } => {
                        if let Some(cols) = infer_statement_columns(
                            &self.db,
                            &self.col_oids,
                            &prepared.stmt,
                            &portal.result_formats,
                        ) {
                            write_row_description(writer, &cols)?;
                        } else {
                            write_no_data(writer)?;
                        }
                    }
                    PortalKind::SessionCompat(s) if s.trim_start().to_ascii_uppercase().starts_with("SHOW") => {
                        let arg = s.trim()[4..].trim().trim_end_matches(';').trim();
                        let fmt0 = *portal.result_formats.first().unwrap_or(&0);
                        if arg.eq_ignore_ascii_case("ALL") {
                            let fmt1 = *portal.result_formats.get(1).unwrap_or(&fmt0);
                            write_row_description(
                                writer,
                                &[
                                    PgColumnDesc {
                                        name: "name".into(),
                                        type_oid: OID_TEXT,
                                        type_size: -1,
                                        format_code: fmt0,
                                    },
                                    PgColumnDesc {
                                        name: "setting".into(),
                                        type_oid: OID_TEXT,
                                        type_size: -1,
                                        format_code: fmt1,
                                    },
                                ],
                            )?;
                        } else {
                            let col = PgColumnDesc {
                                name: arg.to_ascii_lowercase(),
                                type_oid: OID_TEXT,
                                type_size: -1,
                                format_code: fmt0,
                            };
                            write_row_description(writer, &[col])?;
                        }
                    }
                    _ => write_no_data(writer)?,
                }
                self.portals.insert(name, portal);
                Ok(())
            }
            _ => {
                let err = DovetailError::InvalidArgument("Invalid PG Describe target".into());
                self.fail_extended_query(writer, &err)
            }
        }
    }

    fn handle_execute<W: Write>(&mut self, body: &[u8], writer: &mut W) -> io::Result<()> {
        let mut pos = 0usize;
        let portal_name = read_cstr(body, &mut pos)?;
        let max_rows = read_i32(body, &mut pos)?.max(0) as usize;

        let Some(mut portal) = self.portals.remove(&portal_name) else {
            self.fail_extended_sqlstate(
                writer,
                "34000",
                &format!("portal \"{}\" does not exist", portal_name),
            )?;
            return Ok(());
        };

        // If first execution of this portal, evaluate now and populate cursor
        if portal.cached.is_none() {
            match &portal.kind {
                PortalKind::Empty => {
                    write_empty_query_response(writer)?;
                    self.portals.insert(portal_name, portal);
                    return Ok(());
                }
                PortalKind::SessionCompat(raw) => {
                    if self.in_failed_txn {
                        self.fail_extended_sqlstate(
                            writer,
                            "25P02",
                            "current transaction is aborted, commands ignored until end of transaction block",
                        )?;
                        self.portals.insert(portal_name, portal);
                        return Ok(());
                    }
                    if let Some(compat) = self.try_exec_session_compat(raw, writer)? {
                        match compat {
                            CompatOutcome::Command(tag) => {
                                write_command_complete(writer, &tag)?;
                                self.portals.insert(portal_name, portal);
                                return Ok(());
                            }
                            CompatOutcome::Query(res, tag) => {
                                let cols = build_column_descs(&res, None, &portal.result_formats);
                                portal.cached = Some(PortalCursor {
                                    cols,
                                    source: PortalSource::Materialized {
                                        rows: res.rows,
                                        next_idx: 0,
                                        command_tag: tag,
                                    },
                                });
                            }
                        }
                    }
                }
                PortalKind::Dovetail {
                    prepared,
                    params,
                    ddl_sql,
                } => {
                    if self.in_failed_txn {
                        if matches!(
                            prepared.stmt,
                            Statement::Rollback
                                | Statement::RollbackToSavepoint(_)
                                | Statement::Commit
                        ) {
                            let res = if matches!(prepared.stmt, Statement::Commit) {
                                self.portals.clear();
                                self.conn.rollback().map(|_| QueryResult::empty(0))
                            } else {
                                if matches!(prepared.stmt, Statement::Rollback) {
                                    self.portals.clear();
                                }
                                self.conn.execute_prepared(prepared, params)
                            };
                            match res {
                                Ok(_) => {
                                    self.in_failed_txn = false;
                                    write_command_complete(writer, "ROLLBACK")?;
                                    self.portals.insert(portal_name, portal);
                                    return Ok(());
                                }
                                Err(e) => {
                                    self.fail_extended_query(writer, &e)?;
                                    self.portals.insert(portal_name, portal);
                                    return Ok(());
                                }
                            }
                        }
                        self.fail_extended_sqlstate(
                            writer,
                            "25P02",
                            "current transaction is aborted, commands ignored until end of transaction block",
                        )?;
                        self.portals.insert(portal_name, portal);
                        return Ok(());
                    }

                    let is_txn_end = matches!(prepared.stmt, Statement::Commit | Statement::Rollback);
                    if is_txn_end {
                        self.portals.clear();
                    }
                    self.cancel_flag.store(false, Ordering::Relaxed);
                    let _cancel_guard = QueryCancelGuard::enter(self.cancel_flag.clone());

                    match self.conn.open_prepared_cursor(prepared, params) {
                        Ok(mut cur) => {
                            let first_row = match cur.next_row() {
                                Ok(r) => r,
                                Err(e) => {
                                    self.fail_extended_query(writer, &e)?;
                                    self.portals.insert(portal_name, portal);
                                    return Ok(());
                                }
                            };
                            if let Some(ref raw_ddl) = ddl_sql {
                                record_ddl_col_oids(&self.db, &self.col_oids, raw_ddl, &prepared.stmt);
                            }
                            let cols = build_column_descs_streaming(
                                &self.db,
                                &self.col_oids,
                                cur.columns(),
                                first_row.as_deref(),
                                Some(&prepared.stmt),
                                &portal.result_formats,
                            );
                            let done = first_row.is_none();
                            portal.cached = Some(PortalCursor {
                                cols,
                                source: PortalSource::Streaming {
                                    cursor: cur,
                                    peeked: first_row,
                                    rows_sent: 0,
                                    stmt: Some(prepared.stmt.clone()),
                                    done,
                                },
                            });
                        }
                        Err(e) => {
                            self.fail_extended_query(writer, &e)?;
                            self.portals.insert(portal_name, portal);
                            return Ok(());
                        }
                    }
                }
            }
        }

        if let Some(ref mut cur) = portal.cached {
            match &mut cur.source {
                PortalSource::Materialized {
                    rows,
                    next_idx,
                    command_tag,
                } => {
                    let total = rows.len();
                    let end_idx = if max_rows == 0 {
                        total
                    } else {
                        (*next_idx + max_rows).min(total)
                    };
                    self.row_buf.clear();
                    for row in &rows[*next_idx..end_idx] {
                        append_data_row(&mut self.row_buf, row.iter().map(Value::as_ref), &cur.cols, self.db.json_dict());
                        if self.row_buf.len() >= DATA_ROW_FLUSH_THRESHOLD {
                            writer.write_all(&self.row_buf)?;
                            self.row_buf.clear();
                        }
                    }
                    self.flush_row_buf(writer, true)?;
                    *next_idx = end_idx;
                    if *next_idx < total {
                        write_portal_suspended(writer)?;
                    } else {
                        write_command_complete(writer, command_tag)?;
                    }
                }
                PortalSource::Streaming {
                    cursor,
                    peeked,
                    rows_sent,
                    stmt,
                    done,
                } => {
                    let _cancel_guard = QueryCancelGuard::enter(self.cancel_flag.clone());
                    let mut batch_sent = 0usize;
                    let mut stream_err = None;
                    self.row_buf.clear();
                    while max_rows == 0 || batch_sent < max_rows {
                        if self.cancel_flag.load(Ordering::Relaxed) {
                            stream_err = Some(DovetailError::QueryCanceled);
                            break;
                        }
                        if max_rows == 0 && peeked.is_none() && !*done {
                            let (row_buf, dict) = (&mut self.row_buf, self.db.json_dict());
                            let cols = &cur.cols;
                            match cursor.visit_rows(|row| append_data_row(row_buf, row.iter().copied(), cols, dict)) {
                                Ok(rows) => {
                                    *rows_sent += rows;
                                    batch_sent += rows;
                                    *done = rows == 0;
                                }
                                Err(e) => {
                                    stream_err = Some(e);
                                    break;
                                }
                            }
                            if self.row_buf.len() >= DATA_ROW_FLUSH_THRESHOLD {
                                writer.write_all(&self.row_buf)?;
                                self.row_buf.clear();
                            }
                            continue;
                        }
                        let next_opt = if let Some(r) = peeked.take() {
                            Some(r)
                        } else if *done {
                            None
                        } else {
                            match cursor.next_row() {
                                Ok(Some(r)) => Some(r),
                                Ok(None) => {
                                    *done = true;
                                    None
                                }
                                Err(e) => {
                                    stream_err = Some(e);
                                    None
                                }
                            }
                        };
                        let Some(row) = next_opt else {
                            break;
                        };
                        append_data_row(&mut self.row_buf, row.iter().map(Value::as_ref), &cur.cols, self.db.json_dict());
                        *rows_sent += 1;
                        batch_sent += 1;
                        if self.row_buf.len() >= DATA_ROW_FLUSH_THRESHOLD {
                            writer.write_all(&self.row_buf)?;
                            self.row_buf.clear();
                        }
                    }
                    self.flush_row_buf(writer, true)?;
                    if let Some(e) = stream_err {
                        self.fail_extended_query(writer, &e)?;
                        self.portals.insert(portal_name, portal);
                        return Ok(());
                    }
                    if !*done && peeked.is_none() {
                        match cursor.next_row() {
                            Ok(Some(r)) => *peeked = Some(r),
                            Ok(None) => *done = true,
                            Err(e) => {
                                self.fail_extended_query(writer, &e)?;
                                self.portals.insert(portal_name, portal);
                                return Ok(());
                            }
                        }
                    }
                    if peeked.is_some() {
                        write_portal_suspended(writer)?;
                    } else {
                        let tag = command_tag_for(stmt.as_ref(), *rows_sent, cursor.rows_affected());
                        write_command_complete(writer, &tag)?;
                    }
                }
            }
        }
        self.portals.insert(portal_name, portal);
        Ok(())
    }

    fn handle_close<W: Write>(&mut self, body: &[u8], writer: &mut W) -> io::Result<()> {
        if body.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Empty PG Close message",
            ));
        }
        let target = body[0];
        let mut pos = 1usize;
        let name = read_cstr(body, &mut pos)?;
        match target {
            b'S' => {
                self.statements.remove(&name);
            }
            b'P' => {
                self.portals.remove(&name);
            }
            _ => {}
        }
        write_close_complete(writer)
    }

    fn fail_extended_query<W: Write>(
        &mut self,
        writer: &mut W,
        err: &DovetailError,
    ) -> io::Result<()> {
        let code = sqlstate_for_error(err);
        let msg = err.to_string();
        self.fail_extended_sqlstate(writer, code, &msg)
    }

    fn fail_extended_sqlstate<W: Write>(
        &mut self,
        writer: &mut W,
        sqlstate: &str,
        message: &str,
    ) -> io::Result<()> {
        if self.conn.in_transaction() {
            self.in_failed_txn = true;
        }
        self.skip_until_sync = true;
        if self.log_queries {
            eprintln!("[pgwire #{}] ERR [{}]: {}", self.conn_id, sqlstate, message);
        }
        write_error_response(writer, sqlstate, message)?;
        // Flush immediately like PostgreSQL EmitErrorReport()->pq_flush() so clients awaiting
        // an error before sending Sync never stall.
        writer.flush()
    }
}

fn lookup_col_oid(
    col_oids: &ColOidRegistry,
    table_name: &str,
    col_name: &str,
) -> Option<(i32, i16)> {
    let guard = col_oids.read().ok()?;
    guard
        .get(&table_name.to_ascii_lowercase())?
        .get(&col_name.to_ascii_lowercase())
        .copied()
}

fn record_ddl_col_oids(db: &Database, col_oids: &ColOidRegistry, sql: &str, stmt: &Statement) {
    match stmt {
        Statement::DropTable { name, .. } => {
            if let Ok(mut guard) = col_oids.write() {
                guard.remove(&name.to_ascii_lowercase());
            }
        }
        Statement::AlterTable { name, op } => {
            if let Ok(mut guard) = col_oids.write() {
                match op {
                    dovetail_sql::AlterTableOp::RenameTable(new_name) => {
                        guard.remove(&name.to_ascii_lowercase());
                        let fresh = db.table_pg_col_oids(new_name);
                        if fresh.is_empty() {
                            guard.remove(&new_name.to_ascii_lowercase());
                        } else {
                            guard.insert(new_name.to_ascii_lowercase(), fresh);
                        }
                    }
                    _ => {
                        let fresh = db.table_pg_col_oids(name);
                        if fresh.is_empty() {
                            guard.remove(&name.to_ascii_lowercase());
                        } else {
                            guard.insert(name.to_ascii_lowercase(), fresh);
                        }
                    }
                }
            }
        }
        Statement::CreateTable(ct) => {
            // Prefer catalog-persisted narrow PG OIDs captured by the SQL parser.
            let mut overrides = db.table_pg_col_oids(&ct.name);
            // Fallback raw-SQL scan if a statement ever bypassed parser OID capture
            if overrides.is_empty() {
                if let (Some(open), Some(close)) = (sql.find('('), sql.rfind(')')) {
                    if close > open {
                        let body = &sql[open + 1..close];
                        let mut depth = 0i32;
                        let mut in_sq = false;
                        let mut in_dq = false;
                        let mut start = 0usize;
                        let bytes = body.as_bytes();
                        let mut segments = Vec::new();
                        for i in 0..bytes.len() {
                            match bytes[i] {
                                b'\'' if !in_dq => in_sq = !in_sq,
                                b'"' if !in_sq => in_dq = !in_dq,
                                b'(' if !in_sq && !in_dq => depth += 1,
                                b')' if !in_sq && !in_dq => depth -= 1,
                                b',' if !in_sq && !in_dq && depth == 0 => {
                                    segments.push(&body[start..i]);
                                    start = i + 1;
                                }
                                _ => {}
                            }
                        }
                        segments.push(&body[start..]);

                        for seg in segments {
                            let mut toks = seg.split_whitespace();
                            let Some(col_raw) = toks.next() else { continue };
                            let Some(ty_raw) = toks.next() else { continue };
                            let col_clean = col_raw
                                .trim_matches('"')
                                .trim_matches('`')
                                .to_ascii_lowercase();
                            if matches!(
                                col_clean.as_str(),
                                "primary" | "unique" | "foreign" | "constraint" | "check"
                            ) {
                                continue;
                            }
                            let ty_base = ty_raw
                                .split('(')
                                .next()
                                .unwrap_or("")
                                .trim_matches('"')
                                .to_ascii_uppercase();
                            let oid_info = match ty_base.as_str() {
                                "INT" | "INTEGER" | "INT4" | "SERIAL" => Some((OID_INT4, 4)),
                                "SMALLINT" | "INT2" | "SMALLSERIAL" => Some((OID_INT2, 2)),
                                "REAL" | "FLOAT4" => Some((OID_FLOAT4, 4)),
                                "OID" => Some((OID_OID, 4)),
                                _ => None,
                            };
                            if let Some(info) = oid_info {
                                overrides.insert(col_clean, info);
                            }
                        }
                    }
                }
            }
            if let Ok(mut guard) = col_oids.write() {
                if overrides.is_empty() {
                    guard.remove(&ct.name.to_ascii_lowercase());
                } else {
                    guard.insert(ct.name.to_ascii_lowercase(), overrides);
                }
            }
        }
        _ => {}
    }
}

fn is_narrow_oid_override(oid: i32) -> bool {
    matches!(oid, OID_INT4 | OID_INT2 | OID_FLOAT4 | OID_OID)
}

fn build_column_descs_streaming(
    db: &Database,
    col_oids: &ColOidRegistry,
    col_names: &[String],
    first_row: Option<&[Value]>,
    stmt: Option<&Statement>,
    requested_formats: &[i16],
) -> Vec<PgColumnDesc> {
    let inferred = stmt.and_then(|s| infer_statement_columns(db, col_oids, s, requested_formats));
    let mut descs = Vec::with_capacity(col_names.len());
    for (i, col_name) in col_names.iter().enumerate() {
        let mut oid = OID_TEXT;
        let mut size = -1i16;
        let mut resolved = false;
        // Preserve explicit declared PG narrow OIDs (INT4/INT2/FLOAT4/OID) over generic Int64/Float64
        if let Some(ref inf) = inferred {
            if let Some(ic) = inf.get(i) {
                if is_narrow_oid_override(ic.type_oid) {
                    oid = ic.type_oid;
                    size = ic.type_size;
                    resolved = true;
                }
            }
        }
        if !resolved {
            if let Some(row) = first_row {
                if let Some(v) = row.get(i) {
                    if !matches!(v, Value::Null) {
                        let (o, s) = pg_type_info_for_value(v);
                        oid = o;
                        size = s;
                        resolved = true;
                    }
                }
            }
        }
        if !resolved {
            if let Some(ref inf) = inferred {
                if let Some(ic) = inf.get(i) {
                    oid = ic.type_oid;
                    size = ic.type_size;
                }
            }
        }
        let fmt = if requested_formats.is_empty() {
            0
        } else if requested_formats.len() == 1 {
            requested_formats[0]
        } else {
            *requested_formats.get(i).unwrap_or(&0)
        };
        descs.push(PgColumnDesc {
            name: col_name.clone(),
            type_oid: oid,
            type_size: size,
            format_code: fmt,
        });
    }
    descs
}

fn build_column_descs(
    res: &QueryResult,
    _stmt: Option<&Statement>,
    requested_formats: &[i16],
) -> Vec<PgColumnDesc> {
    let mut descs = Vec::with_capacity(res.columns.len());
    for (i, col_name) in res.columns.iter().enumerate() {
        let mut oid = OID_TEXT;
        let mut size = -1i16;
        for row in &res.rows {
            if let Some(v) = row.get(i) {
                if !matches!(v, Value::Null) {
                    let (o, s) = pg_type_info_for_value(v);
                    oid = o;
                    size = s;
                    break;
                }
            }
        }
        let fmt = if requested_formats.is_empty() {
            0
        } else if requested_formats.len() == 1 {
            requested_formats[0]
        } else {
            *requested_formats.get(i).unwrap_or(&0)
        };
        descs.push(PgColumnDesc {
            name: col_name.clone(),
            type_oid: oid,
            type_size: size,
            format_code: fmt,
        });
    }
    descs
}

/// Best-effort static column description for Extended Query `Describe` (before execution!).
fn infer_statement_columns(
    db: &Database,
    col_oids: &ColOidRegistry,
    stmt: &Statement,
    requested_formats: &[i16],
) -> Option<Vec<PgColumnDesc>> {
    let fmt_for = |idx: usize| -> i16 {
        if requested_formats.is_empty() {
            0
        } else if requested_formats.len() == 1 {
            requested_formats[0]
        } else {
            *requested_formats.get(idx).unwrap_or(&0)
        }
    };

    match stmt {
        Statement::Select(sel) => {
            let from_table_name = sel.from.as_ref().and_then(|f| f.table_name());
            let from_schema = from_table_name.and_then(|tn| db.table_schema(tn));
            let mut out = Vec::new();
            for item in &sel.projection {
                match item {
                    dovetail_sql::SelectItem::Wildcard
                    | dovetail_sql::SelectItem::QualifiedWildcard(_) => {
                        if let Some(ref schema) = from_schema {
                            for col in &schema.columns {
                                let (oid, sz) = from_table_name
                                    .and_then(|tn| lookup_col_oid(col_oids, tn, &col.name))
                                    .unwrap_or_else(|| pg_type_info_for_datatype(col.data_type));
                                let idx = out.len();
                                out.push(PgColumnDesc {
                                    name: col.name.clone(),
                                    type_oid: oid,
                                    type_size: sz,
                                    format_code: fmt_for(idx),
                                });
                            }
                        } else {
                            let idx = out.len();
                            out.push(PgColumnDesc {
                                name: "?column?".into(),
                                type_oid: OID_TEXT,
                                type_size: -1,
                                format_code: fmt_for(idx),
                            });
                        }
                    }
                    dovetail_sql::SelectItem::Expr { expr, alias } => {
                        let name = alias.clone().unwrap_or_else(|| match expr {
                            dovetail_sql::Expr::Column { name, .. } => name.clone(),
                            dovetail_sql::Expr::Function { name, .. } => name.clone(),
                            _ => "?column?".into(),
                        });
                        let (oid, sz) = match expr {
                            dovetail_sql::Expr::Column { name: cn, .. } => from_table_name
                                .and_then(|tn| lookup_col_oid(col_oids, tn, cn))
                                .or_else(|| {
                                    from_schema
                                        .as_ref()
                                        .and_then(|s| {
                                            s.column_index(cn).map(|ci| s.columns[ci].data_type)
                                        })
                                        .map(pg_type_info_for_datatype)
                                })
                                .unwrap_or((OID_TEXT, -1)),
                            dovetail_sql::Expr::Literal(dovetail_sql::Literal::Int(_)) => {
                                pg_type_info_for_datatype(dovetail_common::DataType::Int64)
                            }
                            dovetail_sql::Expr::Literal(dovetail_sql::Literal::Float(_)) => {
                                pg_type_info_for_datatype(dovetail_common::DataType::Float64)
                            }
                            dovetail_sql::Expr::Literal(dovetail_sql::Literal::Bool(_)) => {
                                pg_type_info_for_datatype(dovetail_common::DataType::Bool)
                            }
                            dovetail_sql::Expr::Cast { data_type, .. } => {
                                pg_type_info_for_datatype(*data_type)
                            }
                            dovetail_sql::Expr::Function { name, args, .. } => {
                                match name.to_ascii_uppercase().as_str() {
                                    "COUNT" | "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH"
                                    | "OCTET_LENGTH" | "STRPOS" | "POSITION" => {
                                        pg_type_info_for_datatype(dovetail_common::DataType::Int64)
                                    }
                                    "AVG" | "BM25_SCORE" | "SQRT" | "POW" | "POWER" | "EXP"
                                    | "LN" | "LOG" | "SIN" | "COS" | "TAN" => {
                                        pg_type_info_for_datatype(dovetail_common::DataType::Float64)
                                    }
                                    "SUM" => {
                                        if let Some(dovetail_sql::Expr::Column { name: cn, .. }) =
                                            args.first()
                                        {
                                            from_schema
                                                .as_ref()
                                                .and_then(|s| {
                                                    s.column_index(cn)
                                                        .map(|ci| s.columns[ci].data_type)
                                                })
                                                .map(pg_type_info_for_datatype)
                                                .unwrap_or_else(|| {
                                                    pg_type_info_for_datatype(
                                                        dovetail_common::DataType::Int64,
                                                    )
                                                })
                                        } else {
                                            pg_type_info_for_datatype(
                                                dovetail_common::DataType::Int64,
                                            )
                                        }
                                    }
                                    "MIN" | "MAX" | "COALESCE" => {
                                        if let Some(dovetail_sql::Expr::Column { name: cn, .. }) =
                                            args.first()
                                        {
                                            from_schema
                                                .as_ref()
                                                .and_then(|s| {
                                                    s.column_index(cn)
                                                        .map(|ci| s.columns[ci].data_type)
                                                })
                                                .map(pg_type_info_for_datatype)
                                                .unwrap_or((OID_TEXT, -1))
                                        } else {
                                            (OID_TEXT, -1)
                                        }
                                    }
                                    _ => (OID_TEXT, -1),
                                }
                            }
                            _ => (OID_TEXT, -1),
                        };
                        let idx = out.len();
                        out.push(PgColumnDesc {
                            name,
                            type_oid: oid,
                            type_size: sz,
                            format_code: fmt_for(idx),
                        });
                    }
                }
            }
            Some(out)
        }
        Statement::Insert(ins) => ins.returning.as_ref().map(|ret| {
            let schema = db.table_schema(&ins.table_name);
            infer_returning_cols(ret, schema.as_deref(), requested_formats)
        }),
        Statement::Update(upd) => upd.returning.as_ref().map(|ret| {
            let schema = db.table_schema(&upd.table_name);
            infer_returning_cols(ret, schema.as_deref(), requested_formats)
        }),
        Statement::Delete(del) => del.returning.as_ref().map(|ret| {
            let schema = db.table_schema(&del.table_name);
            infer_returning_cols(ret, schema.as_deref(), requested_formats)
        }),
        Statement::Show(_)
        | Statement::DescribeTable(_)
        | Statement::Pragma { .. }
        | Statement::Explain(_)
        | Statement::ExplainAnalyze(_) => Some(vec![PgColumnDesc {
            name: "result".into(),
            type_oid: OID_TEXT,
            type_size: -1,
            format_code: fmt_for(0),
        }]),
        _ => None,
    }
}

fn infer_returning_cols(
    items: &[dovetail_sql::SelectItem],
    schema: Option<&dovetail_common::TableSchema>,
    requested_formats: &[i16],
) -> Vec<PgColumnDesc> {
    let fmt_for = |idx: usize| -> i16 {
        if requested_formats.is_empty() {
            0
        } else if requested_formats.len() == 1 {
            requested_formats[0]
        } else {
            *requested_formats.get(idx).unwrap_or(&0)
        }
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            dovetail_sql::SelectItem::Wildcard
            | dovetail_sql::SelectItem::QualifiedWildcard(_) => {
                if let Some(s) = schema {
                    for col in &s.columns {
                        let (oid, sz) = pg_type_info_for_datatype(col.data_type);
                        let idx = out.len();
                        out.push(PgColumnDesc {
                            name: col.name.clone(),
                            type_oid: oid,
                            type_size: sz,
                            format_code: fmt_for(idx),
                        });
                    }
                }
            }
            dovetail_sql::SelectItem::Expr { expr, alias } => {
                let name = alias.clone().unwrap_or_else(|| match expr {
                    dovetail_sql::Expr::Column { name, .. } => name.clone(),
                    _ => "expr".into(),
                });
                let (oid, sz) = match expr {
                    dovetail_sql::Expr::Column { name: cn, .. } => schema
                        .and_then(|s| s.column_index(cn).map(|ci| s.columns[ci].data_type))
                        .map(pg_type_info_for_datatype)
                        .unwrap_or((OID_TEXT, -1)),
                    _ => (OID_TEXT, -1),
                };
                let idx = out.len();
                out.push(PgColumnDesc {
                    name,
                    type_oid: oid,
                    type_size: sz,
                    format_code: fmt_for(idx),
                });
            }
        }
    }
    out
}

fn count_max_param(stmt: &Statement) -> usize {
    fn walk_expr(e: &dovetail_sql::Expr, max: &mut usize) {
        match e {
            dovetail_sql::Expr::Param(n) => {
                if *n > *max {
                    *max = *n;
                }
            }
            dovetail_sql::Expr::BinaryOp { left, right, .. } => {
                walk_expr(left, max);
                walk_expr(right, max);
            }
            dovetail_sql::Expr::UnaryOp { expr, .. }
            | dovetail_sql::Expr::Cast { expr, .. }
            | dovetail_sql::Expr::IsNull { expr, .. } => walk_expr(expr, max),
            dovetail_sql::Expr::Between {
                expr, low, high, ..
            } => {
                walk_expr(expr, max);
                walk_expr(low, max);
                walk_expr(high, max);
            }
            dovetail_sql::Expr::Like { expr, pattern, .. } => {
                walk_expr(expr, max);
                walk_expr(pattern, max);
            }
            dovetail_sql::Expr::InList { expr, list, .. } => {
                walk_expr(expr, max);
                for x in list {
                    walk_expr(x, max);
                }
            }
            dovetail_sql::Expr::Function { args, filter, .. } => {
                for a in args {
                    walk_expr(a, max);
                }
                if let Some(f) = filter {
                    walk_expr(f, max);
                }
            }
            dovetail_sql::Expr::Case {
                operand,
                when_then,
                else_expr,
            } => {
                if let Some(o) = operand {
                    walk_expr(o, max);
                }
                for (w, t) in when_then {
                    walk_expr(w, max);
                    walk_expr(t, max);
                }
                if let Some(el) = else_expr {
                    walk_expr(el, max);
                }
            }
            dovetail_sql::Expr::InSubquery { expr, subquery, .. } => {
                walk_expr(expr, max);
                walk_select(subquery, max);
            }
            dovetail_sql::Expr::Exists { subquery, .. }
            | dovetail_sql::Expr::ScalarSubquery(subquery) => walk_select(subquery, max),
            _ => {}
        }
    }
    fn walk_select(sel: &dovetail_sql::SelectStmt, max: &mut usize) {
        for cte in &sel.ctes {
            walk_select(&cte.query, max);
        }
        for item in &sel.projection {
            if let dovetail_sql::SelectItem::Expr { expr, .. } = item {
                walk_expr(expr, max);
            }
        }
        if let Some(dovetail_sql::TableFactor::Subquery { query, .. }) = &sel.from {
            walk_select(query, max);
        } else if let Some(dovetail_sql::TableFactor::TableFunction { args, .. }) = &sel.from {
            for a in args {
                walk_expr(a, max);
            }
        }
        if let Some(ref w) = sel.where_clause {
            walk_expr(w, max);
        }
        for g in &sel.group_by {
            walk_expr(g, max);
        }
        if let Some(ref h) = sel.having {
            walk_expr(h, max);
        }
        for ob in &sel.order_by {
            walk_expr(&ob.expr, max);
        }
        for j in &sel.joins {
            if let dovetail_sql::TableFactor::Subquery { query, .. } = &j.right {
                walk_select(query, max);
            } else if let dovetail_sql::TableFactor::TableFunction { args, .. } = &j.right {
                for a in args {
                    walk_expr(a, max);
                }
            }
            if let Some(ref on) = j.on {
                walk_expr(on, max);
            }
        }
        if let Some(ref sop) = sel.set_op {
            walk_select(&sop.right, max);
        }
    }
    let mut m = 0usize;
    match stmt {
        Statement::Select(s) => walk_select(s, &mut m),
        Statement::Insert(ins) => {
            match &ins.source {
                dovetail_sql::InsertSource::Values(rows) => {
                    for r in rows {
                        for e in r {
                            walk_expr(e, &mut m);
                        }
                    }
                }
                dovetail_sql::InsertSource::Query(q) => walk_select(q, &mut m),
            }
            if let Some(ref oc) = ins.on_conflict {
                if let dovetail_sql::OnConflictAction::DoUpdate(assigns) = &oc.action {
                    for (_, e) in assigns {
                        walk_expr(e, &mut m);
                    }
                }
            }
            if let Some(ref ret) = ins.returning {
                for item in ret {
                    if let dovetail_sql::SelectItem::Expr { expr, .. } = item {
                        walk_expr(expr, &mut m);
                    }
                }
            }
        }
        Statement::Update(upd) => {
            for (_, e) in &upd.assignments {
                walk_expr(e, &mut m);
            }
            if let Some(ref w) = upd.where_clause {
                walk_expr(w, &mut m);
            }
            if let Some(ref ret) = upd.returning {
                for item in ret {
                    if let dovetail_sql::SelectItem::Expr { expr, .. } = item {
                        walk_expr(expr, &mut m);
                    }
                }
            }
        }
        Statement::Delete(del) => {
            if let Some(ref w) = del.where_clause {
                walk_expr(w, &mut m);
            }
            if let Some(ref ret) = del.returning {
                for item in ret {
                    if let dovetail_sql::SelectItem::Expr { expr, .. } = item {
                        walk_expr(expr, &mut m);
                    }
                }
            }
        }
        Statement::VacuumInto(e) => walk_expr(e, &mut m),
        Statement::Explain(inner) | Statement::ExplainAnalyze(inner) => {
            m = count_max_param(inner);
        }
        _ => {}
    }
    m
}

fn is_read_only_stmt(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Select(_)
            | Statement::Show(_)
            | Statement::DescribeTable(_)
            | Statement::Pragma { .. }
            | Statement::Explain(_)
    )
}

fn is_pg_int_column_name(col: &str) -> bool {
    matches!(
        col.to_ascii_lowercase().as_str(),
        "oid"
            | "relnamespace"
            | "relowner"
            | "relam"
            | "reltablespace"
            | "reltype"
            | "attrelid"
            | "atttypid"
            | "attnum"
            | "conrelid"
            | "confrelid"
            | "connamespace"
            | "conindid"
            | "indexrelid"
            | "indrelid"
            | "objoid"
            | "classoid"
            | "objsubid"
            | "adrelid"
            | "adnum"
            | "tgrelid"
            | "pronamespace"
            | "typnamespace"
            | "typrelid"
            | "typelem"
            | "defaclnamespace"
            | "inhrelid"
            | "inhparent"
            | "nspowner"
            | "datdba"
            | "encoding"
            | "contoencoding"
    )
}

fn infer_param_oids(
    db: &Database,
    col_oids: &ColOidRegistry,
    stmt: &Statement,
    param_oids: &mut [i32],
) {
    fn col_oid(
        col_name: &str,
        schema: Option<&dovetail_common::TableSchema>,
        col_oids: &ColOidRegistry,
    ) -> Option<i32> {
        if let Some(s) = schema {
            if let Some((oid, _)) = lookup_col_oid(col_oids, &s.name, col_name) {
                return Some(oid);
            }
            if let Some(idx) = s.column_index(col_name) {
                return Some(pg_type_info_for_datatype(s.columns[idx].data_type).0);
            }
        }
        if is_pg_int_column_name(col_name) {
            return Some(OID_INT8);
        }
        None
    }
    fn walk_expr(
        e: &dovetail_sql::Expr,
        schema: Option<&dovetail_common::TableSchema>,
        col_oids: &ColOidRegistry,
        param_oids: &mut [i32],
    ) {
        match e {
            dovetail_sql::Expr::BinaryOp { left, right, .. } => {
                if let (
                    dovetail_sql::Expr::Column { name, .. },
                    dovetail_sql::Expr::Param(p),
                )
                | (
                    dovetail_sql::Expr::Param(p),
                    dovetail_sql::Expr::Column { name, .. },
                ) = (left.as_ref(), right.as_ref())
                {
                    if *p >= 1 && *p <= param_oids.len() && param_oids[*p - 1] == 0 {
                        if let Some(oid) = col_oid(name, schema, col_oids) {
                            param_oids[*p - 1] = oid;
                        }
                    }
                }
                walk_expr(left, schema, col_oids, param_oids);
                walk_expr(right, schema, col_oids, param_oids);
            }
            dovetail_sql::Expr::Cast { expr, data_type } => {
                if let dovetail_sql::Expr::Param(p) = expr.as_ref() {
                    if *p >= 1 && *p <= param_oids.len() && param_oids[*p - 1] == 0 {
                        param_oids[*p - 1] = pg_type_info_for_datatype(*data_type).0;
                    }
                }
                walk_expr(expr, schema, col_oids, param_oids);
            }
            dovetail_sql::Expr::UnaryOp { expr, .. }
            | dovetail_sql::Expr::IsNull { expr, .. } => {
                walk_expr(expr, schema, col_oids, param_oids)
            }
            dovetail_sql::Expr::Between {
                expr, low, high, ..
            } => {
                walk_expr(expr, schema, col_oids, param_oids);
                walk_expr(low, schema, col_oids, param_oids);
                walk_expr(high, schema, col_oids, param_oids);
            }
            dovetail_sql::Expr::Function { name, args, filter, .. } => {
                // `column = ANY($1)`
                if let ("__quantified", [dovetail_sql::Expr::Column { name, .. }, dovetail_sql::Expr::Param(p), ..]) =
                    (name.as_str(), args.as_slice())
                {
                    if *p >= 1 && *p <= param_oids.len() && param_oids[*p - 1] == 0 {
                        if let Some(oid) = col_oid(name, schema, col_oids).and_then(array_oid) {
                            param_oids[*p - 1] = oid;
                        }
                    }
                }
                for a in args {
                    walk_expr(a, schema, col_oids, param_oids);
                }
                if let Some(f) = filter {
                    walk_expr(f, schema, col_oids, param_oids);
                }
            }
            dovetail_sql::Expr::InList { expr, list, .. } => {
                if let dovetail_sql::Expr::Column { name, .. } = expr.as_ref() {
                    if let Some(oid) = col_oid(name, schema, col_oids) {
                        for item in list {
                            if let dovetail_sql::Expr::Param(p) = item {
                                if *p >= 1 && *p <= param_oids.len() && param_oids[*p - 1] == 0 {
                                    param_oids[*p - 1] = oid;
                                }
                            }
                        }
                    }
                }
                walk_expr(expr, schema, col_oids, param_oids);
                for x in list {
                    walk_expr(x, schema, col_oids, param_oids);
                }
            }
            _ => {}
        }
    }
    fn walk_select(
        db: &Database,
        col_oids: &ColOidRegistry,
        sel: &dovetail_sql::SelectStmt,
        param_oids: &mut [i32],
    ) {
        let schema = sel
            .from
            .as_ref()
            .and_then(|f| f.table_name())
            .and_then(|tn| db.table_schema(tn));
        let s_ref = schema.as_deref();
        if let Some(ref w) = sel.where_clause {
            walk_expr(w, s_ref, col_oids, param_oids);
        }
        if let Some(ref h) = sel.having {
            walk_expr(h, s_ref, col_oids, param_oids);
        }
        for j in &sel.joins {
            if let Some(ref on) = j.on {
                walk_expr(on, s_ref, col_oids, param_oids);
            }
        }
        if let Some(ref sop) = sel.set_op {
            walk_select(db, col_oids, &sop.right, param_oids);
        }
    }
    match stmt {
        Statement::Select(s) => walk_select(db, col_oids, s, param_oids),
        Statement::Insert(ins) => {
            let schema = db.table_schema(&ins.table_name);
            if let Some(ref s) = schema {
                if let dovetail_sql::InsertSource::Values(rows) = &ins.source {
                    for r in rows {
                        for (pos, expr) in r.iter().enumerate() {
                            let target_col = if let Some(ref col_names) = ins.columns {
                                col_names.get(pos).and_then(|cn| s.column_index(cn))
                            } else if pos < s.columns.len() {
                                Some(pos)
                            } else {
                                None
                            };
                            if let Some(ci) = target_col {
                                if let dovetail_sql::Expr::Param(p) = expr {
                                    if *p >= 1 && *p <= param_oids.len() && param_oids[*p - 1] == 0 {
                                        param_oids[*p - 1] = lookup_col_oid(
                                            col_oids,
                                            &s.name,
                                            &s.columns[ci].name,
                                        )
                                        .map(|(o, _)| o)
                                        .unwrap_or_else(|| {
                                            pg_type_info_for_datatype(s.columns[ci].data_type).0
                                        });
                                    }
                                }
                            }
                            walk_expr(expr, Some(s.as_ref()), col_oids, param_oids);
                        }
                    }
                } else if let dovetail_sql::InsertSource::Query(q) = &ins.source {
                    walk_select(db, col_oids, q, param_oids);
                }
                if let Some(ref oc) = ins.on_conflict {
                    if let dovetail_sql::OnConflictAction::DoUpdate(assigns) = &oc.action {
                        for (col_name, expr) in assigns {
                            if let dovetail_sql::Expr::Param(p) = expr {
                                if *p >= 1 && *p <= param_oids.len() && param_oids[*p - 1] == 0 {
                                    if let Some(oid) = col_oid(col_name, Some(s.as_ref()), col_oids)
                                    {
                                        param_oids[*p - 1] = oid;
                                    }
                                }
                            }
                            walk_expr(expr, Some(s.as_ref()), col_oids, param_oids);
                        }
                    }
                }
            }
        }
        Statement::Update(upd) => {
            let schema = db.table_schema(&upd.table_name);
            let s_ref = schema.as_deref();
            for (col_name, expr) in &upd.assignments {
                if let dovetail_sql::Expr::Param(p) = expr {
                    if *p >= 1 && *p <= param_oids.len() && param_oids[*p - 1] == 0 {
                        if let Some(oid) = col_oid(col_name, s_ref, col_oids) {
                            param_oids[*p - 1] = oid;
                        }
                    }
                }
                walk_expr(expr, s_ref, col_oids, param_oids);
            }
            if let Some(ref w) = upd.where_clause {
                walk_expr(w, s_ref, col_oids, param_oids);
            }
        }
        Statement::Delete(del) => {
            let schema = db.table_schema(&del.table_name);
            let s_ref = schema.as_deref();
            if let Some(ref w) = del.where_clause {
                walk_expr(w, s_ref, col_oids, param_oids);
            }
        }
        Statement::Explain(inner) | Statement::ExplainAnalyze(inner) => {
            infer_param_oids(db, col_oids, inner, param_oids);
        }
        _ => {}
    }
}

fn is_virtual_system_table(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("pg_catalog.")
        || lower.starts_with("information_schema.")
        || lower.starts_with("pg_")
        || lower == "sqlite_master"
        || lower == "sqlite_schema"
}

fn strip_public_schema(name: &str) -> &str {
    if name.len() > 7 && name[..7].eq_ignore_ascii_case("public.") {
        &name[7..]
    } else {
        name
    }
}

/// Validates referenced tables at Extended Query `Parse` time so missing tables fail with `42P01`
/// immediately (matching PostgreSQL pipeline error semantics in `#38`).
fn validate_parsed_tables(db: &Database, stmt: &Statement) -> dovetail_common::Result<()> {
    fn check_name(db: &Database, name: &str, ctes: &HashSet<String>) -> dovetail_common::Result<()> {
        let stripped = strip_public_schema(name);
        let lower = stripped.to_ascii_lowercase();
        if ctes.contains(&lower)
            || is_virtual_system_table(name)
            || is_virtual_system_table(stripped)
            || db.table_id(stripped).is_some()
            || db.table_id(name).is_some()
            || db.has_view(stripped)
            || db.has_view(name)
        {
            return Ok(());
        }
        Err(DovetailError::InvalidSchema(format!(
            "relation \"{}\" does not exist",
            name
        )))
    }
    fn check_select(
        db: &Database,
        sel: &dovetail_sql::SelectStmt,
        outer_ctes: &HashSet<String>,
    ) -> dovetail_common::Result<()> {
        let mut ctes = outer_ctes.clone();
        for cte in &sel.ctes {
            ctes.insert(cte.name.to_ascii_lowercase());
            check_select(db, &cte.query, &ctes)?;
        }
        if let Some(ref f) = sel.from {
            match f {
                dovetail_sql::TableFactor::Table { name, .. } => check_name(db, name, &ctes)?,
                dovetail_sql::TableFactor::Subquery { query, .. } => check_select(db, query, &ctes)?,
                dovetail_sql::TableFactor::TableFunction { .. } => {}
            }
        }
        for j in &sel.joins {
            match &j.right {
                dovetail_sql::TableFactor::Table { name, .. } => check_name(db, name, &ctes)?,
                dovetail_sql::TableFactor::Subquery { query, .. } => check_select(db, query, &ctes)?,
                dovetail_sql::TableFactor::TableFunction { .. } => {}
            }
        }
        if let Some(ref sop) = sel.set_op {
            check_select(db, &sop.right, &ctes)?;
        }
        Ok(())
    }

    let empty = HashSet::new();
    match stmt {
        Statement::Select(s) => check_select(db, s, &empty),
        Statement::Insert(ins) => {
            check_name(db, &ins.table_name, &empty)?;
            if let dovetail_sql::InsertSource::Query(q) = &ins.source {
                check_select(db, q, &empty)?;
            }
            Ok(())
        }
        Statement::Update(upd) => check_name(db, &upd.table_name, &empty),
        Statement::Delete(del) => check_name(db, &del.table_name, &empty),
        Statement::Explain(inner) | Statement::ExplainAnalyze(inner) => {
            validate_parsed_tables(db, inner)
        }
        _ => Ok(()),
    }
}

fn canonical_param_status_name(k_lower: &str) -> Option<&'static str> {
    match k_lower {
        "client_encoding" => Some("client_encoding"),
        "timezone" => Some("TimeZone"),
        "datestyle" => Some("DateStyle"),
        "application_name" => Some("application_name"),
        _ => None,
    }
}

fn strip_leading_kw<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let trimmed = s.trim_start();
    if trimmed.len() >= kw.len() && trimmed[..kw.len()].eq_ignore_ascii_case(kw) {
        let rest = &trimmed[kw.len()..];
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            return Some(rest.trim_start());
        }
    }
    None
}

fn unquote_guc(s: &str) -> String {
    let t = s.trim().trim_end_matches(';').trim();
    if (t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"')) {
        if t.len() >= 2 {
            return t[1..t.len() - 1].to_owned();
        }
    }
    t.to_owned()
}
