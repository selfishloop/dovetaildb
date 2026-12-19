use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Write};
use std::net::TcpStream;
use std::sync::Arc;

use dovetail_common::{DovetailError, Value};
use dovetail_db::{Connection, Database, PreparedStatement, QueryResult, SqlRowCursor};
use dovetail_sql::{parse_sql, split_sql_statements, Statement};

use crate::wire::{
    command_tag_for, decode_pg_param, pg_type_info_for_datatype, pg_type_info_for_value,
    read_cstr, read_frontend_message, read_i16, read_i32, read_startup_packet, sqlstate_for_error,
    write_auth_cleartext, write_auth_ok, write_backend_key_data, write_bind_complete,
    write_close_complete, write_command_complete, write_data_row, write_empty_query_response,
    write_error_response, write_no_data, write_parameter_description, write_parameter_status,
    write_parse_complete, write_portal_suspended, write_ready_for_query, write_row_description,
    PgColumnDesc, StartupPacket, OID_INT8, OID_TEXT,
};
use crate::PgServerConfig;

enum ParsedKind {
    Empty,
    SessionCompat(String),
    Dovetail(PreparedStatement),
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

/// Runs a single PostgreSQL Wire Protocol v3.0 TCP client session until `Terminate ('X')` or EOF.
pub fn handle_client(stream: TcpStream, db: Arc<Database>, config: Arc<PgServerConfig>, conn_id: i32) {
    let _ = stream.set_nodelay(true);
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream);
    let mut writer = BufWriter::new(stream);

    // 1. Startup Handshake (loop to allow SSLRequest / GSSENCRequest before StartupMessage)
    let startup_params = loop {
        match read_startup_packet(&mut reader) {
            Ok(Some(StartupPacket::SslRequest)) | Ok(Some(StartupPacket::GssEncRequest)) => {
                // Local TCP adapter does not wrap TLS; decline cleanly so clients proceed plaintext.
                if writer.write_all(b"N").is_err() || writer.flush().is_err() {
                    return;
                }
            }
            Ok(Some(StartupPacket::CancelRequest { .. })) | Ok(None) | Err(_) => return,
            Ok(Some(StartupPacket::Startup { params })) => break params,
        }
    };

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
    gucs.insert("transaction_read_only".into(), "off".into());
    gucs.insert("default_transaction_read_only".into(), "off".into());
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

    // 2. Authentication
    if let Some(ref expected_pw) = config.password {
        if write_auth_cleartext(&mut writer).is_err() || writer.flush().is_err() {
            return;
        }
        match read_frontend_message(&mut reader) {
            Ok(Some((b'p', body))) => {
                let mut pos = 0usize;
                let provided = read_cstr(&body, &mut pos).unwrap_or_default();
                if provided != *expected_pw || client_user != config.username {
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
    if write_backend_key_data(&mut writer, conn_id, conn_id.wrapping_mul(2654435761u32 as i32))
        .is_err()
        || write_ready_for_query(&mut writer, b'I').is_err()
        || writer.flush().is_err()
    {
        return;
    }

    // 4. Stateful Session Loop
    let mut session = PgSession {
        db: db.clone(),
        conn: Connection::new(db),
        gucs,
        statements: HashMap::new(),
        portals: HashMap::new(),
        in_failed_txn: false,
        skip_until_sync: false,
        log_queries: config.log_queries,
        conn_id,
    };

    loop {
        let msg = match read_frontend_message(&mut reader) {
            Ok(Some(m)) => m,
            Ok(None) | Err(_) => break,
        };
        let (tag, body) = msg;
        if tag == b'X' {
            break; // Terminate
        }

        if session.skip_until_sync && tag != b'S' {
            continue;
        }

        let io_res = match tag {
            b'Q' => session.handle_simple_query(&body, &mut writer),
            b'P' => session.handle_parse(&body, &mut writer),
            b'B' => session.handle_bind(&body, &mut writer),
            b'D' => session.handle_describe(&body, &mut writer),
            b'E' => session.handle_execute(&body, &mut writer),
            b'C' => session.handle_close(&body, &mut writer),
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
        if io_res.is_err() {
            break;
        }
    }
}

struct PgSession {
    db: Arc<Database>,
    conn: Connection,
    gucs: HashMap<String, String>,
    statements: HashMap<String, StoredStatement>,
    portals: HashMap<String, StoredPortal>,
    in_failed_txn: bool,
    skip_until_sync: bool,
    log_queries: bool,
    conn_id: i32,
}

impl PgSession {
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
        up.starts_with("ROLLBACK") || up.starts_with("ABORT")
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
                    if k == "client_encoding" || k == "timezone" || k == "datestyle" || k == "application_name" {
                        write_parameter_status(writer, &k, &v)?;
                    }
                } else {
                    let parts: Vec<&str> = rest.splitn(3, char::is_whitespace).collect();
                    if parts.len() >= 3 && parts[1].eq_ignore_ascii_case("TO") {
                        let k = parts[0].trim().to_ascii_lowercase();
                        let v = unquote_guc(parts[2]);
                        self.gucs.insert(k.clone(), v.clone());
                        if k == "client_encoding" || k == "timezone" || k == "datestyle" || k == "application_name" {
                            write_parameter_status(writer, &k, &v)?;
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
                    let name = target
                        .strip_prefix("PREPARE")
                        .or_else(|| target.strip_prefix("prepare"))
                        .unwrap_or(target)
                        .trim();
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
                        match self.conn.execute_stmt(&stmt, &[]) {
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
                        for row in &res.rows {
                            write_data_row(writer, row, &cols, self.db.json_dict())?;
                        }
                        write_command_complete(writer, &tag)?;
                    }
                }
                continue;
            }

            let stmt = match parse_sql(raw) {
                Ok(s) => s,
                Err(e) => {
                    if self.conn.in_transaction() {
                        self.in_failed_txn = true;
                    }
                    write_error_response(writer, sqlstate_for_error(&e), &e.to_string())?;
                    break;
                }
            };

            match self.conn.open_cursor(raw, &[]) {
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
                            cur.columns(),
                            first_row.as_deref(),
                            Some(&stmt),
                            &[],
                        );
                        write_row_description(writer, &cols)?;
                        if let Some(r0) = first_row {
                            write_data_row(writer, &r0, &cols, self.db.json_dict())?;
                            row_count += 1;
                        }
                        let mut stream_err = None;
                        loop {
                            match cur.next_row() {
                                Ok(Some(row)) => {
                                    write_data_row(writer, &row, &cols, self.db.json_dict())?;
                                    row_count += 1;
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    stream_err = Some(e);
                                    break;
                                }
                            }
                        }
                        if let Some(e) = stream_err {
                            if self.conn.in_transaction() {
                                self.in_failed_txn = true;
                            }
                            write_error_response(writer, sqlstate_for_error(&e), &e.to_string())?;
                            break;
                        }
                    }
                    let tag = command_tag_for(Some(&stmt), row_count, cur.rows_affected());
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

        let slices = split_sql_statements(&query);
        let kind = if slices.is_empty() {
            ParsedKind::Empty
        } else if slices.len() == 1 && Self::is_session_compat_sql(slices[0]) {
            ParsedKind::SessionCompat(slices[0].to_owned())
        } else {
            match self.conn.prepare(&query) {
                Ok(prep) => {
                    // Infer parameter count & missing OIDs from `$N` AST usage (e.g. `relnamespace = $1` -> INT8)
                    let max_p = count_max_param(&prep.stmt);
                    if param_oids.len() < max_p {
                        param_oids.resize(max_p, 0);
                    }
                    infer_param_oids(&self.db, &prep.stmt, &mut param_oids);
                    for oid in &mut param_oids {
                        if *oid == 0 {
                            *oid = OID_TEXT;
                        }
                    }
                    ParsedKind::Dovetail(prep)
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
            let err = DovetailError::InvalidArgument(format!(
                "Prepared statement '{}' does not exist",
                stmt_name
            ));
            self.fail_extended_query(writer, &err)?;
            return Ok(());
        };

        let portal_kind = match &stored.kind {
            ParsedKind::Empty => PortalKind::Empty,
            ParsedKind::SessionCompat(s) => PortalKind::SessionCompat(s.clone()),
            ParsedKind::Dovetail(prep) => {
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
                    let err = DovetailError::InvalidArgument(format!(
                        "Prepared statement '{}' does not exist",
                        name
                    ));
                    self.fail_extended_query(writer, &err)?;
                    return Ok(());
                };
                write_parameter_description(writer, &stored.param_oids)?;
                match &stored.kind {
                    ParsedKind::Dovetail(prep) => {
                        if let Some(cols) = infer_statement_columns(&self.db, &prep.stmt, &[]) {
                            write_row_description(writer, &cols)?;
                        } else {
                            write_no_data(writer)?;
                        }
                    }
                    ParsedKind::SessionCompat(s) if s.trim_start().to_ascii_uppercase().starts_with("SHOW") => {
                        let col = PgColumnDesc {
                            name: s.trim()[4..].trim().to_ascii_lowercase(),
                            type_oid: OID_TEXT,
                            type_size: -1,
                            format_code: 0,
                        };
                        write_row_description(writer, &[col])?;
                    }
                    _ => write_no_data(writer)?,
                }
                Ok(())
            }
            b'P' => {
                let Some(mut portal) = self.portals.remove(&name) else {
                    let err = DovetailError::InvalidArgument(format!(
                        "Portal '{}' does not exist",
                        name
                    ));
                    self.fail_extended_query(writer, &err)?;
                    return Ok(());
                };
                // For read-only portals (SELECT/SHOW/DESCRIBE/PRAGMA/EXPLAIN), populate the cursor
                // once here so `RowDescription` matches `DataRow` 100% accurately (essential for
                // JDBC/DBeaver queries like `SELECT c.oid, c.* FROM pg_catalog.pg_class c`).
                if portal.cached.is_none() && !self.in_failed_txn {
                    match &portal.kind {
                        PortalKind::Dovetail { prepared, params }
                            if is_read_only_stmt(&prepared.stmt) =>
                        {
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
                        if let Some(cols) =
                            infer_statement_columns(&self.db, &prepared.stmt, &portal.result_formats)
                        {
                            write_row_description(writer, &cols)?;
                        } else {
                            write_no_data(writer)?;
                        }
                    }
                    PortalKind::SessionCompat(s) if s.trim_start().to_ascii_uppercase().starts_with("SHOW") => {
                        let col = PgColumnDesc {
                            name: s.trim()[4..].trim().to_ascii_lowercase(),
                            type_oid: OID_TEXT,
                            type_size: -1,
                            format_code: *portal.result_formats.first().unwrap_or(&0),
                        };
                        write_row_description(writer, &[col])?;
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
            let err = DovetailError::InvalidArgument(format!(
                "Portal '{}' does not exist",
                portal_name
            ));
            self.fail_extended_query(writer, &err)?;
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
                        write_error_response(
                            writer,
                            "25P02",
                            "current transaction is aborted, commands ignored until end of transaction block",
                        )?;
                        self.skip_until_sync = true;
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
                PortalKind::Dovetail { prepared, params } => {
                    if self.in_failed_txn {
                        if matches!(
                            prepared.stmt,
                            Statement::Rollback | Statement::RollbackToSavepoint(_)
                        ) {
                            match self.conn.execute_prepared(prepared, params) {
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
                        write_error_response(
                            writer,
                            "25P02",
                            "current transaction is aborted, commands ignored until end of transaction block",
                        )?;
                        self.skip_until_sync = true;
                        self.portals.insert(portal_name, portal);
                        return Ok(());
                    }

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
                            let cols = build_column_descs_streaming(
                                &self.db,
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
                    for row in &rows[*next_idx..end_idx] {
                        write_data_row(writer, row, &cur.cols, self.db.json_dict())?;
                    }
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
                    let mut batch_sent = 0usize;
                    let mut stream_err = None;
                    while max_rows == 0 || batch_sent < max_rows {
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
                        write_data_row(writer, &row, &cur.cols, self.db.json_dict())?;
                        *rows_sent += 1;
                        batch_sent += 1;
                    }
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
        if self.conn.in_transaction() {
            self.in_failed_txn = true;
        }
        self.skip_until_sync = true;
        if self.log_queries {
            eprintln!("[pgwire #{}] ERR [{}]: {}", self.conn_id, sqlstate_for_error(err), err);
        }
        write_error_response(writer, sqlstate_for_error(err), &err.to_string())
    }
}

fn build_column_descs_streaming(
    db: &Database,
    col_names: &[String],
    first_row: Option<&[Value]>,
    stmt: Option<&Statement>,
    requested_formats: &[i16],
) -> Vec<PgColumnDesc> {
    let inferred = stmt.and_then(|s| infer_statement_columns(db, s, requested_formats));
    let mut descs = Vec::with_capacity(col_names.len());
    for (i, col_name) in col_names.iter().enumerate() {
        let mut oid = OID_TEXT;
        let mut size = -1i16;
        let mut resolved = false;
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
            let from_schema = sel
                .from
                .as_ref()
                .and_then(|f| f.table_name())
                .and_then(|tn| db.table_schema(tn));
            let mut out = Vec::new();
            for item in &sel.projection {
                match item {
                    dovetail_sql::SelectItem::Wildcard
                    | dovetail_sql::SelectItem::QualifiedWildcard(_) => {
                        if let Some(ref schema) = from_schema {
                            for col in &schema.columns {
                                let (oid, sz) = pg_type_info_for_datatype(col.data_type);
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
                            dovetail_sql::Expr::Column { name: cn, .. } => from_schema
                                .as_ref()
                                .and_then(|s| s.column_index(cn).map(|ci| s.columns[ci].data_type))
                                .map(pg_type_info_for_datatype)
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
        for item in &sel.projection {
            if let dovetail_sql::SelectItem::Expr { expr, .. } = item {
                walk_expr(expr, max);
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
        for j in &sel.joins {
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
        Statement::Insert(ins) => match &ins.source {
            dovetail_sql::InsertSource::Values(rows) => {
                for r in rows {
                    for e in r {
                        walk_expr(e, &mut m);
                    }
                }
            }
            dovetail_sql::InsertSource::Query(q) => walk_select(q, &mut m),
        },
        Statement::Update(upd) => {
            for (_, e) in &upd.assignments {
                walk_expr(e, &mut m);
            }
            if let Some(ref w) = upd.where_clause {
                walk_expr(w, &mut m);
            }
        }
        Statement::Delete(del) => {
            if let Some(ref w) = del.where_clause {
                walk_expr(w, &mut m);
            }
        }
        Statement::VacuumInto(e) => walk_expr(e, &mut m),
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

fn infer_param_oids(db: &Database, stmt: &Statement, param_oids: &mut [i32]) {
    fn col_oid(col_name: &str, schema: Option<&dovetail_common::TableSchema>) -> Option<i32> {
        if let Some(s) = schema {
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
                        if let Some(oid) = col_oid(name, schema) {
                            param_oids[*p - 1] = oid;
                        }
                    }
                }
                walk_expr(left, schema, param_oids);
                walk_expr(right, schema, param_oids);
            }
            dovetail_sql::Expr::UnaryOp { expr, .. }
            | dovetail_sql::Expr::Cast { expr, .. }
            | dovetail_sql::Expr::IsNull { expr, .. } => walk_expr(expr, schema, param_oids),
            dovetail_sql::Expr::Between {
                expr, low, high, ..
            } => {
                walk_expr(expr, schema, param_oids);
                walk_expr(low, schema, param_oids);
                walk_expr(high, schema, param_oids);
            }
            dovetail_sql::Expr::Function { args, filter, .. } => {
                for a in args {
                    walk_expr(a, schema, param_oids);
                }
                if let Some(f) = filter {
                    walk_expr(f, schema, param_oids);
                }
            }
            dovetail_sql::Expr::InList { expr, list, .. } => {
                if let dovetail_sql::Expr::Column { name, .. } = expr.as_ref() {
                    if let Some(oid) = col_oid(name, schema) {
                        for item in list {
                            if let dovetail_sql::Expr::Param(p) = item {
                                if *p >= 1 && *p <= param_oids.len() && param_oids[*p - 1] == 0 {
                                    param_oids[*p - 1] = oid;
                                }
                            }
                        }
                    }
                }
                walk_expr(expr, schema, param_oids);
                for x in list {
                    walk_expr(x, schema, param_oids);
                }
            }
            _ => {}
        }
    }
    fn walk_select(db: &Database, sel: &dovetail_sql::SelectStmt, param_oids: &mut [i32]) {
        let schema = sel
            .from
            .as_ref()
            .and_then(|f| f.table_name())
            .and_then(|tn| db.table_schema(tn));
        let s_ref = schema.as_deref();
        if let Some(ref w) = sel.where_clause {
            walk_expr(w, s_ref, param_oids);
        }
        if let Some(ref h) = sel.having {
            walk_expr(h, s_ref, param_oids);
        }
        for j in &sel.joins {
            if let Some(ref on) = j.on {
                walk_expr(on, s_ref, param_oids);
            }
        }
        if let Some(ref sop) = sel.set_op {
            walk_select(db, &sop.right, param_oids);
        }
    }
    match stmt {
        Statement::Select(s) => walk_select(db, s, param_oids),
        Statement::Update(upd) => {
            let schema = db.table_schema(&upd.table_name);
            let s_ref = schema.as_deref();
            if let Some(ref w) = upd.where_clause {
                walk_expr(w, s_ref, param_oids);
            }
        }
        Statement::Delete(del) => {
            let schema = db.table_schema(&del.table_name);
            let s_ref = schema.as_deref();
            if let Some(ref w) = del.where_clause {
                walk_expr(w, s_ref, param_oids);
            }
        }
        _ => {}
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
