use std::io::{self, Read, Write};

use dovetail_common::{ValueRef, 
    format_date_days, format_time_micros, format_uuid, parse_date_str, parse_time_str,
    parse_uuid_str, DataType, Decimal, DovetailError, Value,
};
use dovetail_json::{DjbRef, JsonKeyDict};
use dovetail_sql::Statement;

// Standard PostgreSQL Wire Protocol v3.0 Constants
pub const PG_PROTOCOL_V3: u32 = 196608; // (3 << 16) | 0
pub const PG_SSL_REQUEST_CODE: u32 = 80877103;
pub const PG_GSSENC_REQUEST_CODE: u32 = 80877104;
pub const PG_CANCEL_REQUEST_CODE: u32 = 80877102;

// Standard PostgreSQL Type OIDs
pub const OID_BOOL: i32 = 16;
pub const OID_BYTEA: i32 = 17;
pub const OID_CHAR: i32 = 18;
pub const OID_NAME: i32 = 19;
pub const OID_INT8: i32 = 20;
pub const OID_INT2: i32 = 21;
pub const OID_INT4: i32 = 23;
pub const OID_TEXT: i32 = 25;
pub const OID_OID: i32 = 26;
pub const OID_FLOAT4: i32 = 700;
pub const OID_FLOAT8: i32 = 701;
pub const OID_TEXT_ARRAY: i32 = 1009;
pub const OID_BPCHAR: i32 = 1042;
pub const OID_VARCHAR: i32 = 1043;
pub const OID_DATE: i32 = 1082;
pub const OID_TIME: i32 = 1083;
pub const OID_TIMESTAMP: i32 = 1114;
pub const OID_TIMESTAMPTZ: i32 = 1184;
pub const OID_NUMERIC: i32 = 1700;
pub const OID_REGCLASS: i32 = 2205;
pub const OID_UUID: i32 = 2950;
pub const OID_JSON: i32 = 114;
pub const OID_JSONB: i32 = 3802;

/// PostgreSQL array types as `(element type, array type)`.
const ARRAY_OIDS: [(i32, i32); 14] = [
    (OID_BOOL, 1000),
    (OID_INT2, 1005),
    (OID_INT4, 1007),
    (OID_TEXT, OID_TEXT_ARRAY),
    (OID_BPCHAR, 1014),
    (OID_VARCHAR, 1015),
    (OID_INT8, 1016),
    (OID_FLOAT4, 1021),
    (OID_FLOAT8, 1022),
    (OID_TIMESTAMP, 1115),
    (OID_DATE, 1182),
    (OID_TIMESTAMPTZ, 1185),
    (OID_NUMERIC, 1231),
    (OID_UUID, 2951),
];

/// The type of an array of `element`.
pub fn array_oid(element: i32) -> Option<i32> {
    ARRAY_OIDS.iter().find(|(e, _)| *e == element).map(|(_, array)| *array)
}

/// Maximum incoming PG protocol packet length (64 MiB guard against malformed frames).
const MAX_PACKET_LEN: usize = 64 * 1024 * 1024;

/// PostgreSQL type metadata `(oid, type_size)`.
#[inline]
pub fn pg_type_info_for_value(val: &Value) -> (i32, i16) {
    match val {
        Value::Bool(_) => (OID_BOOL, 1),
        Value::Int64(_) => (OID_INT8, 8),
        Value::Float64(_) => (OID_FLOAT8, 8),
        Value::Timestamp(_) => (OID_TIMESTAMP, 8),
        Value::TimestampTz(_) => (OID_TIMESTAMPTZ, 8),
        Value::Text(_) | Value::Null => (OID_TEXT, -1),
        Value::Blob(_) => (OID_BYTEA, -1),
        Value::Jsonb(_) => (OID_JSONB, -1),
        Value::Decimal(_) => (OID_NUMERIC, -1),
        Value::Date(_) => (OID_DATE, 4),
        Value::Time(_) => (OID_TIME, 8),
        Value::Uuid(_) => (OID_UUID, 16),
        Value::Array(_) => (OID_TEXT_ARRAY, -1),
    }
}

#[inline]
pub fn pg_type_info_for_datatype(dt: DataType) -> (i32, i16) {
    match dt {
        DataType::Bool => (OID_BOOL, 1),
        DataType::Int64 => (OID_INT8, 8),
        DataType::Float64 => (OID_FLOAT8, 8),
        DataType::Timestamp => (OID_TIMESTAMP, 8),
        DataType::TimestampTz => (OID_TIMESTAMPTZ, 8),
        DataType::Text => (OID_TEXT, -1),
        DataType::Blob => (OID_BYTEA, -1),
        DataType::Jsonb => (OID_JSONB, -1),
        DataType::Decimal => (OID_NUMERIC, -1),
        DataType::Date => (OID_DATE, 4),
        DataType::Time => (OID_TIME, 8),
        DataType::Uuid => (OID_UUID, 16),
        DataType::Array => (OID_TEXT_ARRAY, -1),
    }
}

/// Column description sent inside a PG `RowDescription ('T')` message.
#[derive(Debug, Clone)]
pub struct PgColumnDesc {
    pub name: String,
    pub type_oid: i32,
    pub type_size: i16,
    pub format_code: i16, // 0 = text, 1 = binary
}

/// Incoming startup packet read before the typed message loop begins.
#[derive(Debug)]
pub enum StartupPacket {
    SslRequest,
    GssEncRequest,
    CancelRequest { pid: i32, secret: i32 },
    Startup { params: Vec<(String, String)> },
}

/// Reads an untyped PostgreSQL startup packet: `[len: i32][code: u32][payload...]`.
pub fn read_startup_packet<R: Read>(reader: &mut R) -> io::Result<Option<StartupPacket>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let total_len = u32::from_be_bytes(len_buf) as usize;
    if total_len < 8 || total_len > MAX_PACKET_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid PostgreSQL startup packet length: {}", total_len),
        ));
    }
    let mut body = vec![0u8; total_len - 4];
    reader.read_exact(&mut body)?;
    let code = u32::from_be_bytes(body[0..4].try_into().unwrap());
    match code {
        PG_SSL_REQUEST_CODE => Ok(Some(StartupPacket::SslRequest)),
        PG_GSSENC_REQUEST_CODE => Ok(Some(StartupPacket::GssEncRequest)),
        PG_CANCEL_REQUEST_CODE => {
            if body.len() >= 12 {
                let pid = i32::from_be_bytes(body[4..8].try_into().unwrap());
                let secret = i32::from_be_bytes(body[8..12].try_into().unwrap());
                Ok(Some(StartupPacket::CancelRequest { pid, secret }))
            } else {
                Ok(Some(StartupPacket::CancelRequest { pid: 0, secret: 0 }))
            }
        }
        PG_PROTOCOL_V3 => {
            let mut params = Vec::new();
            let mut pos = 4usize;
            while pos < body.len() {
                if body[pos] == 0 {
                    break;
                }
                let k_end = body[pos..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| pos + p)
                    .unwrap_or(body.len());
                let key = String::from_utf8_lossy(&body[pos..k_end]).into_owned();
                pos = (k_end + 1).min(body.len());
                if pos >= body.len() {
                    break;
                }
                let v_end = body[pos..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| pos + p)
                    .unwrap_or(body.len());
                let val = String::from_utf8_lossy(&body[pos..v_end]).into_owned();
                pos = (v_end + 1).min(body.len());
                params.push((key, val));
            }
            Ok(Some(StartupPacket::Startup { params }))
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Unsupported PostgreSQL protocol version: {}", other),
        )),
    }
}

/// Reads a standard typed PostgreSQL frontend message into a caller-owned reusable buffer:
/// `[tag: u8][len: i32][body...]`. Returns `Ok(None)` cleanly on EOF.
pub fn read_frontend_message_into<R: Read>(
    reader: &mut R,
    body: &mut Vec<u8>,
) -> io::Result<Option<u8>> {
    let mut hdr = [0u8; 5];
    match reader.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let tag = hdr[0];
    let total_len = u32::from_be_bytes(hdr[1..5].try_into().unwrap()) as usize;
    if total_len < 4 || total_len > MAX_PACKET_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid PostgreSQL message length: {}", total_len),
        ));
    }
    let body_len = total_len - 4;
    body.resize(body_len, 0);
    if body_len > 0 {
        reader.read_exact(body)?;
    }
    Ok(Some(tag))
}

/// Reads a standard typed PostgreSQL frontend message: `[tag: u8][len: i32][body...]`.
/// Returns `Ok(None)` cleanly on EOF.
pub fn read_frontend_message<R: Read>(reader: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut body = Vec::new();
    match read_frontend_message_into(reader, &mut body)? {
        Some(tag) => Ok(Some((tag, body))),
        None => Ok(None),
    }
}

/// Reads a NUL-terminated UTF-8 CString from `buf` starting at `*pos`.
pub fn read_cstr(buf: &[u8], pos: &mut usize) -> io::Result<String> {
    if *pos >= buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Unexpected end of PG frame reading CString",
        ));
    }
    let end = buf[*pos..]
        .iter()
        .position(|&b| b == 0)
        .map(|off| *pos + off)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Unterminated PG CString"))?;
    let s = String::from_utf8_lossy(&buf[*pos..end]).into_owned();
    *pos = end + 1;
    Ok(s)
}

pub fn read_i16(buf: &[u8], pos: &mut usize) -> io::Result<i16> {
    if *pos + 2 > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Truncated i16 in PG frame",
        ));
    }
    let v = i16::from_be_bytes(buf[*pos..*pos + 2].try_into().unwrap());
    *pos += 2;
    Ok(v)
}

pub fn read_i32(buf: &[u8], pos: &mut usize) -> io::Result<i32> {
    if *pos + 4 > buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Truncated i32 in PG frame",
        ));
    }
    let v = i32::from_be_bytes(buf[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    Ok(v)
}

// ============================================================================
// Backend Message Writers
// ============================================================================

fn write_msg<W: Write>(w: &mut W, tag: u8, payload: &[u8]) -> io::Result<()> {
    let len = (4 + payload.len()) as u32;
    w.write_all(&[tag])?;
    w.write_all(&len.to_be_bytes())?;
    w.write_all(payload)
}

pub fn write_auth_ok<W: Write>(w: &mut W) -> io::Result<()> {
    write_msg(w, b'R', &0i32.to_be_bytes())
}

pub fn write_auth_cleartext<W: Write>(w: &mut W) -> io::Result<()> {
    write_msg(w, b'R', &3i32.to_be_bytes())
}

pub fn write_parameter_status<W: Write>(w: &mut W, name: &str, value: &str) -> io::Result<()> {
    let mut buf = Vec::with_capacity(name.len() + value.len() + 2);
    buf.extend_from_slice(name.as_bytes());
    buf.push(0);
    buf.extend_from_slice(value.as_bytes());
    buf.push(0);
    write_msg(w, b'S', &buf)
}

pub fn write_backend_key_data<W: Write>(w: &mut W, pid: i32, secret: i32) -> io::Result<()> {
    let mut buf = [0u8; 8];
    buf[0..4].copy_from_slice(&pid.to_be_bytes());
    buf[4..8].copy_from_slice(&secret.to_be_bytes());
    write_msg(w, b'K', &buf)
}

/// `txn_state`: `b'I'` = Idle, `b'T'` = InTransaction, `b'E'` = FailedTransaction.
pub fn write_ready_for_query<W: Write>(w: &mut W, txn_state: u8) -> io::Result<()> {
    write_msg(w, b'Z', &[txn_state])
}

pub fn write_parse_complete<W: Write>(w: &mut W) -> io::Result<()> {
    write_msg(w, b'1', &[])
}

pub fn write_bind_complete<W: Write>(w: &mut W) -> io::Result<()> {
    write_msg(w, b'2', &[])
}

pub fn write_close_complete<W: Write>(w: &mut W) -> io::Result<()> {
    write_msg(w, b'3', &[])
}

pub fn write_no_data<W: Write>(w: &mut W) -> io::Result<()> {
    write_msg(w, b'n', &[])
}

pub fn write_empty_query_response<W: Write>(w: &mut W) -> io::Result<()> {
    write_msg(w, b'I', &[])
}

pub fn write_portal_suspended<W: Write>(w: &mut W) -> io::Result<()> {
    write_msg(w, b's', &[])
}

pub fn write_command_complete<W: Write>(w: &mut W, tag: &str) -> io::Result<()> {
    let tb = tag.as_bytes();
    let msg_len = (4 + tb.len() + 1) as u32;
    if tb.len() <= 58 {
        let mut stack = [0u8; 64];
        stack[0] = b'C';
        stack[1..5].copy_from_slice(&msg_len.to_be_bytes());
        stack[5..5 + tb.len()].copy_from_slice(tb);
        stack[5 + tb.len()] = 0;
        return w.write_all(&stack[..6 + tb.len()]);
    }
    w.write_all(&[b'C'])?;
    w.write_all(&msg_len.to_be_bytes())?;
    w.write_all(tb)?;
    w.write_all(&[0u8])
}

pub fn write_parameter_description<W: Write>(w: &mut W, param_oids: &[i32]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(2 + param_oids.len() * 4);
    buf.extend_from_slice(&(param_oids.len() as i16).to_be_bytes());
    for &oid in param_oids {
        buf.extend_from_slice(&oid.to_be_bytes());
    }
    write_msg(w, b't', &buf)
}

pub fn write_row_description<W: Write>(w: &mut W, cols: &[PgColumnDesc]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(2 + cols.len() * 28);
    buf.extend_from_slice(&(cols.len() as i16).to_be_bytes());
    for c in cols {
        buf.extend_from_slice(c.name.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&0i32.to_be_bytes()); // table OID
        buf.extend_from_slice(&0i16.to_be_bytes()); // column attr num
        buf.extend_from_slice(&c.type_oid.to_be_bytes());
        buf.extend_from_slice(&c.type_size.to_be_bytes());
        buf.extend_from_slice(&(-1i32).to_be_bytes()); // type modifier
        buf.extend_from_slice(&c.format_code.to_be_bytes());
    }
    write_msg(w, b'T', &buf)
}

/// Fast zero-allocation base-10 `i64` formatter directly into `out`.
#[inline]
fn append_i64_ascii(out: &mut Vec<u8>, n: i64) {
    let mut tmp = [0u8; 20];
    let neg = n < 0;
    let mut v = n.unsigned_abs();
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if neg {
        out.push(b'-');
    }
    out.extend_from_slice(&tmp[i..]);
}

/// Encodes a non-null value directly into `out` (zero intermediate heap allocation on hot types!).
#[inline]
pub fn append_pg_value_with_oid(
    out: &mut Vec<u8>,
    val: ValueRef<'_>,
    format_code: i16,
    type_oid: i32,
    dict: &JsonKeyDict,
) {
    if format_code == 1 {
        match (val, type_oid) {
            (ValueRef::Int64(n), OID_INT4 | OID_OID | OID_REGCLASS) => {
                out.extend_from_slice(&(n as i32).to_be_bytes());
                return;
            }
            (ValueRef::Int64(n), OID_INT2) => {
                out.extend_from_slice(&(n as i16).to_be_bytes());
                return;
            }
            (ValueRef::Float64(f), OID_FLOAT4) => {
                out.extend_from_slice(&(f as f32).to_be_bytes());
                return;
            }
            _ => {}
        }
        match val {
            ValueRef::Bool(b) => out.push(if b { 1 } else { 0 }),
            ValueRef::Int64(n) => out.extend_from_slice(&n.to_be_bytes()),
            ValueRef::Float64(f) => out.extend_from_slice(&f.to_be_bytes()),
            ValueRef::Blob(b) => out.extend_from_slice(b),
            ValueRef::Uuid(u) => out.extend_from_slice(&u),
            ValueRef::Jsonb(b) => {
                out.push(1u8);
                if let Ok(d) = DjbRef::new(b) {
                    let s = d.to_owned_value(dict).to_json_string();
                    out.extend_from_slice(s.as_bytes());
                }
            }
            ValueRef::Date(days_unix) => {
                let pg_days = days_unix - 10_957;
                out.extend_from_slice(&pg_days.to_be_bytes());
            }
            ValueRef::Time(micros) => out.extend_from_slice(&micros.to_be_bytes()),
            ValueRef::Timestamp(unix_secs) | ValueRef::TimestampTz(unix_secs) => {
                let pg_micros = (unix_secs - 946_684_800).saturating_mul(1_000_000);
                out.extend_from_slice(&pg_micros.to_be_bytes());
            }
            ValueRef::Text(s) => out.extend_from_slice(s.as_bytes()),
            ValueRef::Decimal(d) => out.extend_from_slice(&encode_pg_numeric_binary(d)),
            ValueRef::Array(b) => out.extend_from_slice(&encode_pg_array_binary(b, dict)),
            ValueRef::Null => {}
        }
        return;
    }

    // Standard PostgreSQL Text Wire Format (format_code == 0)
    match val {
        ValueRef::Null => {}
        ValueRef::Bool(b) => out.push(if b { b't' } else { b'f' }),
        ValueRef::Int64(n) => append_i64_ascii(out, n),
        ValueRef::Float64(f) => {
            let _ = write!(out, "{}", f);
        }
        ValueRef::Text(s) => out.extend_from_slice(s.as_bytes()),
        ValueRef::Decimal(d) => {
            let _ = write!(out, "{}", d);
        }
        ValueRef::Date(d) => out.extend_from_slice(format_date_days(d).as_bytes()),
        ValueRef::Time(t) => out.extend_from_slice(format_time_micros(t).as_bytes()),
        ValueRef::Uuid(u) => out.extend_from_slice(format_uuid(&u).as_bytes()),
        ValueRef::Timestamp(secs) => {
            out.extend_from_slice(dovetail_common::format_timestamp_iso(secs).as_bytes());
        }
        ValueRef::TimestampTz(secs) => {
            out.extend_from_slice(dovetail_common::format_timestamptz_iso(secs).as_bytes());
        }
        ValueRef::Blob(b) => {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            out.reserve(2 + b.len() * 2);
            out.extend_from_slice(b"\\x");
            for &byte in b {
                out.push(HEX[(byte >> 4) as usize]);
                out.push(HEX[(byte & 0x0F) as usize]);
            }
        }
        ValueRef::Jsonb(b) => {
            if let Ok(d) = DjbRef::new(b) {
                let s = d.to_owned_value(dict).to_json_string();
                out.extend_from_slice(s.as_bytes());
            }
        }
        ValueRef::Array(b) => {
            let s = format_pg_array_text(b, dict);
            out.extend_from_slice(s.as_bytes());
        }
    }
}

/// Appends a complete PostgreSQL `DataRow ('D')` frame directly into `buf` with ZERO per-row or
/// per-cell heap allocations for primitive, text, and blob columns!
pub fn append_data_row<'a>(
    buf: &mut Vec<u8>,
    row: impl ExactSizeIterator<Item = ValueRef<'a>>,
    cols: &[PgColumnDesc],
    dict: &JsonKeyDict,
) {
    let msg_start = buf.len();
    buf.reserve(7 + row.len() * 16);
    buf.push(b'D');
    buf.extend_from_slice(&[0u8; 4]); // placeholder for total message length
    buf.extend_from_slice(&(row.len() as i16).to_be_bytes());
    for (idx, val) in row.enumerate() {
        if matches!(val, ValueRef::Null) {
            buf.extend_from_slice(&(-1i32).to_be_bytes());
            continue;
        }
        let (fmt, oid) = cols
            .get(idx)
            .map(|c| (c.format_code, c.type_oid))
            .unwrap_or((0, OID_TEXT));
        let len_pos = buf.len();
        buf.extend_from_slice(&[0u8; 4]); // placeholder for column byte length
        let val_start = buf.len();
        append_pg_value_with_oid(buf, val, fmt, oid, dict);
        let val_len = (buf.len() - val_start) as i32;
        buf[len_pos..len_pos + 4].copy_from_slice(&val_len.to_be_bytes());
    }
    let total_len = (buf.len() - msg_start - 1) as u32;
    buf[msg_start + 1..msg_start + 5].copy_from_slice(&total_len.to_be_bytes());
}

pub fn write_data_row<W: Write>(
    w: &mut W,
    row: &[Value],
    cols: &[PgColumnDesc],
    dict: &JsonKeyDict,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(7 + row.len() * 16);
    append_data_row(&mut buf, row.iter().map(Value::as_ref), cols, dict);
    w.write_all(&buf)
}

pub fn write_error_response<W: Write>(
    w: &mut W,
    sqlstate: &str,
    message: &str,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(32 + message.len());
    // S: Severity
    buf.push(b'S');
    buf.extend_from_slice(b"ERROR\0");
    // V: Non-localized severity
    buf.push(b'V');
    buf.extend_from_slice(b"ERROR\0");
    // C: SQLSTATE code
    buf.push(b'C');
    buf.extend_from_slice(sqlstate.as_bytes());
    buf.push(0);
    // M: Message
    buf.push(b'M');
    buf.extend_from_slice(message.replace('\0', " ").as_bytes());
    buf.push(0);
    // Terminator
    buf.push(0);
    write_msg(w, b'E', &buf)
}

/// Maps `DovetailError` into standard PostgreSQL 5-character SQLSTATE codes.
pub fn sqlstate_for_error(err: &DovetailError) -> &'static str {
    match err {
        DovetailError::DuplicateKey => "23505", // unique_violation
        DovetailError::TxnAborted(_) => "40001", // serialization_failure
        DovetailError::TypeMismatch { .. } => "42804", // datatype_mismatch
        DovetailError::InvalidSchema(msg) => {
            if msg.contains("already exists") {
                "42P07" // duplicate_table
            } else if msg.contains("not found") || msg.contains("does not exist") {
                "42P01" // undefined_table / undefined_column
            } else {
                "42601"
            }
        }
        DovetailError::InvalidArgument(msg) => {
            if msg.contains("Foreign key") {
                "23503" // foreign_key_violation
            } else if msg.contains("CHECK constraint") {
                "23514" // check_violation
            } else if msg.contains("NOT NULL") {
                "23502" // not_null_violation
            } else if msg.contains("division by zero") || msg.contains("Division by zero") {
                "22012"
            } else if msg.contains("out of range") {
                "22008" // datetime_field_overflow
            } else if msg.contains("Invalid timestamp")
                || msg.contains("Invalid TIMESTAMP")
                || msg.contains("Invalid DATE")
                || msg.contains("Invalid TIME")
            {
                "22007" // invalid_datetime_format
            } else {
                "42601" // syntax_error / invalid argument
            }
        }
        DovetailError::Corruption(_) => "XX001",
        DovetailError::Io(_) => "58030",
        DovetailError::QueryCanceled => "57014", // query_canceled
        _ => "XX000",
    }
}

/// Computes the PostgreSQL `CommandComplete` tag (e.g. `SELECT 5`, `INSERT 0 2`, `CREATE TABLE`).
pub fn command_tag_for(stmt: Option<&Statement>, rows_len: usize, rows_affected: u64) -> String {
    match stmt {
        Some(Statement::Select(_))
        | Some(Statement::Show(_))
        | Some(Statement::DescribeTable(_))
        | Some(Statement::Pragma { .. })
        | Some(Statement::Explain(_))
        | Some(Statement::ExplainAnalyze(_)) => format!("SELECT {}", rows_len),
        Some(Statement::Insert(_)) => format!("INSERT 0 {}", rows_affected),
        Some(Statement::Update(_)) => format!("UPDATE {}", rows_affected),
        Some(Statement::Delete(_)) => format!("DELETE {}", rows_affected),
        Some(Statement::CreateTable(_)) => "CREATE TABLE".into(),
        Some(Statement::DropTable { .. }) => "DROP TABLE".into(),
        Some(Statement::AlterTable { .. }) => "ALTER TABLE".into(),
        Some(Statement::TruncateTable { .. }) => "TRUNCATE TABLE".into(),
        Some(Statement::CreateIndex(_)) => "CREATE INDEX".into(),
        Some(Statement::DropIndex { .. }) => "DROP INDEX".into(),
        Some(Statement::CreateView { .. }) => "CREATE VIEW".into(),
        Some(Statement::DropView { .. }) => "DROP VIEW".into(),
        Some(Statement::CreateTrigger(_)) => "CREATE TRIGGER".into(),
        Some(Statement::DropTrigger { .. }) => "DROP TRIGGER".into(),
        Some(Statement::Begin) => "BEGIN".into(),
        Some(Statement::Commit) => "COMMIT".into(),
        Some(Statement::Rollback) => "ROLLBACK".into(),
        Some(Statement::Savepoint(_)) => "SAVEPOINT".into(),
        Some(Statement::RollbackToSavepoint(_)) => "ROLLBACK".into(),
        Some(Statement::ReleaseSavepoint(_)) => "RELEASE".into(),
        Some(Statement::Checkpoint) => "CHECKPOINT".into(),
        Some(Statement::Vacuum) | Some(Statement::VacuumInto(_)) => "VACUUM".into(),
        Some(Statement::Analyze { .. }) => "ANALYZE".into(),
        Some(Statement::Copy(_)) => format!("COPY {}", rows_affected),
        None => format!("SELECT {}", rows_len),
    }
}

// ============================================================================
// Value Encoding (Backend -> Client) & Parameter Decoding (Client -> Backend)
// ============================================================================

/// Encodes a `Value` in PostgreSQL text (`format_code = 0`) or binary (`format_code = 1`) wire format,
/// honoring narrower declared PG wire OIDs (`OID_INT4`, `OID_INT2`, `OID_FLOAT4`, `OID_OID`) in binary mode.
pub fn encode_pg_value_with_oid(
    val: &Value,
    format_code: i16,
    type_oid: i32,
    dict: &JsonKeyDict,
) -> Vec<u8> {
    if format_code == 1 {
        match (val, type_oid) {
            (Value::Int64(n), OID_INT4 | OID_OID | OID_REGCLASS) => {
                return (*n as i32).to_be_bytes().to_vec();
            }
            (Value::Int64(n), OID_INT2) => {
                return (*n as i16).to_be_bytes().to_vec();
            }
            (Value::Float64(f), OID_FLOAT4) => {
                return (*f as f32).to_be_bytes().to_vec();
            }
            _ => {}
        }
    }
    encode_pg_value(val, format_code, dict)
}

/// Encodes a `Value` in PostgreSQL text (`format_code = 0`) or binary (`format_code = 1`) wire format.
pub fn encode_pg_value(val: &Value, format_code: i16, dict: &JsonKeyDict) -> Vec<u8> {
    if format_code == 1 {
        match val {
            Value::Bool(b) => return vec![if *b { 1 } else { 0 }],
            Value::Int64(n) => return n.to_be_bytes().to_vec(),
            Value::Float64(f) => return f.to_be_bytes().to_vec(),
            Value::Blob(b) => return b.clone(),
            Value::Uuid(u) => return u.to_vec(),
            Value::Jsonb(b) => {
                // PG binary JSONB format: version byte 0x01 followed by UTF-8 JSON text
                let json_s = DjbRef::new(b)
                    .map(|d| d.to_owned_value(dict).to_json_string())
                    .unwrap_or_default();
                let mut out = Vec::with_capacity(1 + json_s.len());
                out.push(1u8);
                out.extend_from_slice(json_s.as_bytes());
                return out;
            }
            Value::Date(days_unix) => {
                // PG binary DATE: days since 2000-01-01 (10957 days after 1970-01-01)
                let pg_days = days_unix - 10_957;
                return pg_days.to_be_bytes().to_vec();
            }
            Value::Time(micros) => return micros.to_be_bytes().to_vec(),
            Value::Timestamp(unix_secs) | Value::TimestampTz(unix_secs) => {
                // PG binary TIMESTAMP / TIMESTAMPTZ: microseconds since 2000-01-01 00:00:00 UTC
                let pg_micros = (unix_secs - 946_684_800).saturating_mul(1_000_000);
                return pg_micros.to_be_bytes().to_vec();
            }
            Value::Text(s) => return s.as_bytes().to_vec(),
            Value::Decimal(d) => return encode_pg_numeric_binary(*d),
            Value::Array(b) => return encode_pg_array_binary(b, dict),
            Value::Null => return Vec::new(),
        }
    }

    // Standard PostgreSQL Text Wire Format (format_code == 0)
    match val {
        Value::Null => Vec::new(),
        Value::Bool(b) => (if *b { b"t" } else { b"f" }).to_vec(),
        Value::Int64(n) => n.to_string().into_bytes(),
        Value::Float64(f) => f.to_string().into_bytes(),
        Value::Text(s) => s.as_bytes().to_vec(),
        Value::Decimal(d) => d.to_string().into_bytes(),
        Value::Date(d) => format_date_days(*d).into_bytes(),
        Value::Time(t) => format_time_micros(*t).into_bytes(),
        Value::Uuid(u) => format_uuid(u).into_bytes(),
        Value::Timestamp(secs) => dovetail_common::format_timestamp_iso(*secs).into_bytes(),
        Value::TimestampTz(secs) => dovetail_common::format_timestamptz_iso(*secs).into_bytes(),
        Value::Blob(b) => {
            // PostgreSQL hex bytea output format: `\x<hex>`
            let mut out = String::with_capacity(2 + b.len() * 2);
            out.push_str("\\x");
            for byte in b {
                out.push_str(&format!("{:02x}", byte));
            }
            out.into_bytes()
        }
        Value::Jsonb(b) => DjbRef::new(b)
            .map(|d| d.to_owned_value(dict).to_json_string())
            .unwrap_or_default()
            .into_bytes(),
        Value::Array(b) => format_pg_array_text(b, dict).into_bytes(),
    }
}

fn format_pg_array_text(djb_bytes: &[u8], dict: &JsonKeyDict) -> String {
    let Ok(doc) = DjbRef::new(djb_bytes) else {
        return "{}".into();
    };
    let owned = doc.to_owned_value(dict);
    match owned {
        dovetail_json::JsonValue::Array(items) => {
            let mut out = String::from("{");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                match item {
                    dovetail_json::JsonValue::Null => out.push_str("NULL"),
                    dovetail_json::JsonValue::Bool(b) => out.push_str(if *b { "t" } else { "f" }),
                    dovetail_json::JsonValue::Int(n) => out.push_str(&n.to_string()),
                    dovetail_json::JsonValue::Float(f) => out.push_str(&f.to_string()),
                    dovetail_json::JsonValue::String(s) => {
                        let needs_quote = s.is_empty()
                            || s.eq_ignore_ascii_case("null")
                            || s.chars().any(|c| {
                                c.is_whitespace() || matches!(c, ',' | '"' | '\\' | '{' | '}')
                            });
                        if needs_quote {
                            out.push('"');
                            for ch in s.chars() {
                                if ch == '"' || ch == '\\' {
                                    out.push('\\');
                                }
                                out.push(ch);
                            }
                            out.push('"');
                        } else {
                            out.push_str(s);
                        }
                    }
                    other => {
                        let js = other.to_json_string();
                        out.push('"');
                        for ch in js.chars() {
                            if ch == '"' || ch == '\\' {
                                out.push('\\');
                            }
                            out.push(ch);
                        }
                        out.push('"');
                    }
                }
            }
            out.push('}');
            out
        }
        other => other.to_json_string(),
    }
}

/// Constant-time byte slice equality check for password verification.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max_len {
        let ba = *a.get(i).unwrap_or(&0);
        let bb = *b.get(i).unwrap_or(&0);
        diff |= (ba ^ bb) as usize;
    }
    diff == 0
}

/// Encodes a `Decimal` in PostgreSQL binary `NUMERIC` wire format (base-10000 NBASE digits).
pub fn encode_pg_numeric_binary(d: Decimal) -> Vec<u8> {
    let dscale = d.scale as u16;
    if d.mantissa == 0 {
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(&0i16.to_be_bytes()); // ndigits
        out.extend_from_slice(&0i16.to_be_bytes()); // weight
        out.extend_from_slice(&0u16.to_be_bytes()); // sign (positive)
        out.extend_from_slice(&dscale.to_be_bytes());
        return out;
    }
    let sign: u16 = if d.mantissa < 0 { 0x4000 } else { 0x0000 };
    let frac_groups = (d.scale as usize + 3) / 4;
    let pad = frac_groups * 4 - d.scale as usize;
    let mut scaled = d.mantissa.unsigned_abs() * 10u128.pow(pad as u32);
    let mut rev_digits: Vec<i16> = Vec::new();
    while scaled > 0 {
        rev_digits.push((scaled % 10_000) as i16);
        scaled /= 10_000;
    }
    rev_digits.reverse();
    let weight = (rev_digits.len() as i32 - frac_groups as i32 - 1) as i16;
    while rev_digits.last() == Some(&0) {
        rev_digits.pop();
    }
    let mut out = Vec::with_capacity(8 + rev_digits.len() * 2);
    out.extend_from_slice(&(rev_digits.len() as i16).to_be_bytes());
    out.extend_from_slice(&weight.to_be_bytes());
    out.extend_from_slice(&sign.to_be_bytes());
    out.extend_from_slice(&dscale.to_be_bytes());
    for dig in rev_digits {
        out.extend_from_slice(&dig.to_be_bytes());
    }
    out
}

/// Decodes PostgreSQL binary `NUMERIC` wire format into `Decimal`.
pub fn decode_pg_numeric_binary(raw: &[u8]) -> dovetail_common::Result<Decimal> {
    if raw.len() < 8 {
        return Err(DovetailError::InvalidArgument(
            "Truncated binary NUMERIC parameter".into(),
        ));
    }
    let ndigits = i16::from_be_bytes(raw[0..2].try_into().unwrap());
    let weight = i16::from_be_bytes(raw[2..4].try_into().unwrap());
    let sign = u16::from_be_bytes(raw[4..6].try_into().unwrap());
    let dscale = u16::from_be_bytes(raw[6..8].try_into().unwrap());
    if ndigits < 0 || raw.len() != 8 + (ndigits as usize) * 2 {
        return Err(DovetailError::InvalidArgument(
            "Invalid binary NUMERIC digit count".into(),
        ));
    }
    if sign != 0x0000 && sign != 0x4000 {
        return Err(DovetailError::InvalidArgument(
            "Unsupported binary NUMERIC special value (NaN/Infinity)".into(),
        ));
    }
    let n = ndigits as usize;
    if n == 0 {
        return Ok(Decimal::new(0, dscale.min(28) as u8));
    }
    let mut digits = Vec::with_capacity(n);
    for i in 0..n {
        let off = 8 + i * 2;
        let d = i16::from_be_bytes(raw[off..off + 2].try_into().unwrap());
        if !(0..10_000).contains(&d) {
            return Err(DovetailError::InvalidArgument(
                "Out-of-range binary NUMERIC base-10000 digit".into(),
            ));
        }
        digits.push(d);
    }

    let mut s = String::with_capacity(48);
    if sign == 0x4000 {
        s.push('-');
    }
    // Integer part: groups from weight down to 0
    if weight < 0 {
        s.push('0');
    } else {
        for g in 0..=(weight as usize) {
            let val = *digits.get(g).unwrap_or(&0);
            if g == 0 {
                s.push_str(&val.to_string());
            } else {
                s.push_str(&format!("{:04}", val));
            }
        }
    }
    // Fractional part: groups below 0 up to dscale digits
    if dscale > 0 {
        s.push('.');
        let mut frac = String::new();
        let needed_groups = (dscale as usize + 3) / 4;
        for fg in 0..needed_groups {
            let g_idx = weight as i32 + 1 + fg as i32;
            let val = if g_idx < 0 {
                0
            } else {
                *digits.get(g_idx as usize).unwrap_or(&0)
            };
            frac.push_str(&format!("{:04}", val));
        }
        s.push_str(&frac[..dscale as usize]);
    }
    Decimal::parse_str(&s)
}

/// Encodes a `Value::Array` (DJB array) in PostgreSQL binary `TEXT[]` format.
pub fn encode_pg_array_binary(djb_bytes: &[u8], dict: &JsonKeyDict) -> Vec<u8> {
    let items = DjbRef::new(djb_bytes)
        .ok()
        .map(|d| d.to_owned_value(dict))
        .and_then(|v| match v {
            dovetail_json::JsonValue::Array(arr) => Some(arr),
            _ => None,
        })
        .unwrap_or_default();

    if items.is_empty() {
        let mut out = Vec::with_capacity(12);
        out.extend_from_slice(&0i32.to_be_bytes()); // ndim = 0
        out.extend_from_slice(&0i32.to_be_bytes()); // has_null = 0
        out.extend_from_slice(&OID_TEXT.to_be_bytes());
        return out;
    }

    let has_null: i32 = if items
        .iter()
        .any(|x| matches!(x, dovetail_json::JsonValue::Null))
    {
        1
    } else {
        0
    };
    let mut out = Vec::with_capacity(20 + items.len() * 12);
    out.extend_from_slice(&1i32.to_be_bytes()); // ndim = 1
    out.extend_from_slice(&has_null.to_be_bytes());
    out.extend_from_slice(&OID_TEXT.to_be_bytes());
    out.extend_from_slice(&(items.len() as i32).to_be_bytes()); // dim length
    out.extend_from_slice(&1i32.to_be_bytes()); // lower bound = 1
    for item in items {
        match item {
            dovetail_json::JsonValue::Null => out.extend_from_slice(&(-1i32).to_be_bytes()),
            dovetail_json::JsonValue::String(s) => {
                out.extend_from_slice(&(s.len() as i32).to_be_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            dovetail_json::JsonValue::Bool(b) => {
                let b_s = if b { "t" } else { "f" };
                out.extend_from_slice(&(b_s.len() as i32).to_be_bytes());
                out.extend_from_slice(b_s.as_bytes());
            }
            dovetail_json::JsonValue::Int(n) => {
                let s = n.to_string();
                out.extend_from_slice(&(s.len() as i32).to_be_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            dovetail_json::JsonValue::Float(f) => {
                let s = f.to_string();
                out.extend_from_slice(&(s.len() as i32).to_be_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            other => {
                let s = other.to_json_string();
                out.extend_from_slice(&(s.len() as i32).to_be_bytes());
                out.extend_from_slice(s.as_bytes());
            }
        }
    }
    out
}

/// Decodes PostgreSQL binary `ARRAY` format into a DJB `Value::Array`.
pub fn decode_pg_array_binary(raw: &[u8], dict: &JsonKeyDict) -> dovetail_common::Result<Vec<u8>> {
    if raw.len() < 12 {
        return Err(DovetailError::InvalidArgument(
            "Truncated binary ARRAY parameter".into(),
        ));
    }
    let ndim = i32::from_be_bytes(raw[0..4].try_into().unwrap());
    let _has_null = i32::from_be_bytes(raw[4..8].try_into().unwrap());
    let elem_oid = i32::from_be_bytes(raw[8..12].try_into().unwrap());
    if ndim == 0 {
        return dovetail_json::parse_json_to_djb("[]", dict);
    }
    if ndim != 1 || raw.len() < 20 {
        return Err(DovetailError::InvalidArgument(format!(
            "Unsupported binary ARRAY dimension count {}",
            ndim
        )));
    }
    let dim_len = i32::from_be_bytes(raw[12..16].try_into().unwrap());
    if dim_len < 0 {
        return Err(DovetailError::InvalidArgument(
            "Negative binary ARRAY length".into(),
        ));
    }
    let mut pos = 20usize;
    let mut items = Vec::with_capacity((dim_len as usize).min(raw.len() / 4));
    for _ in 0..dim_len {
        if pos + 4 > raw.len() {
            return Err(DovetailError::InvalidArgument(
                "Truncated binary ARRAY element length".into(),
            ));
        }
        let elen = i32::from_be_bytes(raw[pos..pos + 4].try_into().unwrap());
        pos += 4;
        if elen < 0 {
            items.push(dovetail_json::JsonValue::Null);
        } else {
            let ulen = elen as usize;
            if pos + ulen > raw.len() {
                return Err(DovetailError::InvalidArgument(
                    "Truncated binary ARRAY element payload".into(),
                ));
            }
            let item = decode_pg_param(&raw[pos..pos + ulen], 1, elem_oid, dict)?;
            items.push(match item {
                Value::Int64(n) => dovetail_json::JsonValue::Int(n),
                Value::Float64(f) => dovetail_json::JsonValue::Float(f),
                Value::Bool(b) => dovetail_json::JsonValue::Bool(b),
                Value::Text(s) => dovetail_json::JsonValue::String(s),
                Value::Decimal(d) => dovetail_json::JsonValue::String(d.to_string()),
                Value::Uuid(u) => dovetail_json::JsonValue::String(dovetail_common::format_uuid(&u)),
                Value::Date(d) => dovetail_json::JsonValue::String(dovetail_common::format_date_days(d)),
                Value::Timestamp(t) => {
                    dovetail_json::JsonValue::String(dovetail_common::format_timestamp_iso(t))
                }
                Value::TimestampTz(t) => {
                    dovetail_json::JsonValue::String(dovetail_common::format_timestamptz_iso(t))
                }
                _ => {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Unsupported binary ARRAY element OID {}",
                        elem_oid
                    )));
                }
            });
            pos += ulen;
        }
    }
    let json = dovetail_json::JsonValue::Array(items).to_json_string();
    dovetail_json::parse_json_to_djb(&json, dict)
}

/// Decodes PostgreSQL text array literal (`{a,"b,c",NULL}`) into a DJB `Value::Array`.
pub fn decode_pg_array_text(s: &str, dict: &JsonKeyDict) -> dovetail_common::Result<Vec<u8>> {
    let t = s.trim();
    if !(t.starts_with('{') && t.ends_with('}')) {
        return Err(DovetailError::InvalidArgument(format!(
            "Invalid PostgreSQL array literal '{}'",
            s
        )));
    }
    let inner = &t[1..t.len() - 1];
    if inner.is_empty() {
        return dovetail_json::parse_json_to_djb("[]", dict);
    }
    let mut items = Vec::new();
    let mut chars = inner.chars().peekable();
    while chars.peek().is_some() {
        if chars.peek() == Some(&'"') {
            chars.next();
            let mut val = String::new();
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    if let Some(esc) = chars.next() {
                        val.push(esc);
                    }
                } else if ch == '"' {
                    break;
                } else {
                    val.push(ch);
                }
            }
            items.push(dovetail_json::JsonValue::String(val));
            if chars.peek() == Some(&',') {
                chars.next();
            }
        } else {
            let mut val = String::new();
            while let Some(&ch) = chars.peek() {
                if ch == ',' {
                    chars.next();
                    break;
                }
                val.push(ch);
                chars.next();
            }
            if val.eq_ignore_ascii_case("NULL") {
                items.push(dovetail_json::JsonValue::Null);
            } else {
                items.push(dovetail_json::JsonValue::String(val));
            }
        }
    }
    let json = dovetail_json::JsonValue::Array(items).to_json_string();
    dovetail_json::parse_json_to_djb(&json, dict)
}

/// Decodes a PostgreSQL Extended Query `Bind` parameter (text or binary) into a DovetailDB `Value`.
pub fn decode_pg_param(
    raw: &[u8],
    format_code: i16,
    type_oid: i32,
    dict: &JsonKeyDict,
) -> dovetail_common::Result<Value> {
    if format_code == 1 {
        return match type_oid {
            OID_BOOL => {
                if raw.len() != 1 {
                    return Err(DovetailError::InvalidArgument("Invalid binary BOOL length".into()));
                }
                Ok(Value::Bool(raw[0] != 0))
            }
            OID_INT2 => {
                if raw.len() != 2 {
                    return Err(DovetailError::InvalidArgument("Invalid binary INT2 length".into()));
                }
                Ok(Value::Int64(i16::from_be_bytes(raw.try_into().unwrap()) as i64))
            }
            OID_INT4 | OID_OID | OID_REGCLASS => {
                if raw.len() != 4 {
                    return Err(DovetailError::InvalidArgument("Invalid binary INT4 length".into()));
                }
                Ok(Value::Int64(i32::from_be_bytes(raw.try_into().unwrap()) as i64))
            }
            OID_INT8 => {
                if raw.len() != 8 {
                    return Err(DovetailError::InvalidArgument("Invalid binary INT8 length".into()));
                }
                Ok(Value::Int64(i64::from_be_bytes(raw.try_into().unwrap())))
            }
            OID_FLOAT4 => {
                if raw.len() != 4 {
                    return Err(DovetailError::InvalidArgument("Invalid binary FLOAT4 length".into()));
                }
                Ok(Value::Float64(
                    f32::from_be_bytes(raw.try_into().unwrap()) as f64,
                ))
            }
            OID_FLOAT8 => {
                if raw.len() != 8 {
                    return Err(DovetailError::InvalidArgument("Invalid binary FLOAT8 length".into()));
                }
                Ok(Value::Float64(f64::from_be_bytes(raw.try_into().unwrap())))
            }
            OID_UUID => {
                if raw.len() != 16 {
                    return Err(DovetailError::InvalidArgument("Invalid binary UUID length".into()));
                }
                let mut u = [0u8; 16];
                u.copy_from_slice(raw);
                Ok(Value::Uuid(u))
            }
            OID_DATE => {
                if raw.len() != 4 {
                    return Err(DovetailError::InvalidArgument("Invalid binary DATE length".into()));
                }
                let pg_days = i32::from_be_bytes(raw.try_into().unwrap());
                Ok(Value::Date(pg_days + 10_957))
            }
            OID_TIME => {
                if raw.len() != 8 {
                    return Err(DovetailError::InvalidArgument("Invalid binary TIME length".into()));
                }
                Ok(Value::Time(i64::from_be_bytes(raw.try_into().unwrap())))
            }
            OID_TIMESTAMP => {
                if raw.len() != 8 {
                    return Err(DovetailError::InvalidArgument("Invalid binary TIMESTAMP length".into()));
                }
                let pg_micros = i64::from_be_bytes(raw.try_into().unwrap());
                Ok(Value::Timestamp(pg_micros.div_euclid(1_000_000) + 946_684_800))
            }
            OID_TIMESTAMPTZ => {
                if raw.len() != 8 {
                    return Err(DovetailError::InvalidArgument("Invalid binary TIMESTAMPTZ length".into()));
                }
                let pg_micros = i64::from_be_bytes(raw.try_into().unwrap());
                Ok(Value::TimestampTz(pg_micros.div_euclid(1_000_000) + 946_684_800))
            }
            OID_NUMERIC => Ok(Value::Decimal(decode_pg_numeric_binary(raw)?)),
            oid if ARRAY_OIDS.iter().any(|(_, array)| *array == oid) => {
                Ok(Value::Array(decode_pg_array_binary(raw, dict)?))
            }
            OID_BYTEA => Ok(Value::Blob(raw.to_vec())),
            OID_JSON => {
                let s = std::str::from_utf8(raw)
                    .map_err(|_| DovetailError::InvalidArgument("Invalid UTF-8 JSON param".into()))?;
                Ok(Value::Jsonb(dovetail_json::parse_json_to_djb(s, dict)?))
            }
            OID_JSONB => {
                let slice = if raw.first() == Some(&1u8) {
                    &raw[1..]
                } else {
                    raw
                };
                let s = std::str::from_utf8(slice)
                    .map_err(|_| DovetailError::InvalidArgument("Invalid UTF-8 JSONB param".into()))?;
                Ok(Value::Jsonb(dovetail_json::parse_json_to_djb(s, dict)?))
            }
            OID_TEXT | OID_VARCHAR | OID_NAME | OID_CHAR | OID_BPCHAR | 0 => {
                let s = std::str::from_utf8(raw)
                    .map_err(|_| DovetailError::InvalidArgument("Invalid UTF-8 text param".into()))?;
                Ok(Value::Text(s.to_owned()))
            }
            other => Err(DovetailError::InvalidArgument(format!(
                "Unsupported binary parameter OID {}",
                other
            ))),
        };
    }

    // Text format parameter decoding
    let s = std::str::from_utf8(raw)
        .map_err(|_| DovetailError::InvalidArgument("Invalid UTF-8 parameter".into()))?;
    match type_oid {
        OID_BOOL => {
            let lower = s.trim().to_ascii_lowercase();
            let b = match lower.as_str() {
                "t" | "true" | "1" | "yes" | "y" | "on" => true,
                "f" | "false" | "0" | "no" | "n" | "off" => false,
                _ => {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Invalid boolean parameter '{}'",
                        s
                    )));
                }
            };
            Ok(Value::Bool(b))
        }
        OID_INT2 | OID_INT4 | OID_INT8 | OID_OID | OID_REGCLASS => {
            let n = s.trim().parse::<i64>().map_err(|_| {
                DovetailError::InvalidArgument(format!("Invalid integer parameter '{}'", s))
            })?;
            Ok(Value::Int64(n))
        }
        OID_FLOAT4 | OID_FLOAT8 => {
            let f = s.trim().parse::<f64>().map_err(|_| {
                DovetailError::InvalidArgument(format!("Invalid float parameter '{}'", s))
            })?;
            Ok(Value::Float64(f))
        }
        OID_NUMERIC => Ok(Value::Decimal(Decimal::parse_str(s)?)),
        OID_DATE => Ok(Value::Date(parse_date_str(s)?)),
        OID_TIME => Ok(Value::Time(parse_time_str(s)?)),
        OID_TIMESTAMP => Ok(Value::Timestamp(dovetail_common::parse_timestamp_str(s)?)),
        OID_TIMESTAMPTZ => Ok(Value::TimestampTz(dovetail_common::parse_timestamptz_str(s)?)),
        OID_UUID => Ok(Value::Uuid(parse_uuid_str(s)?)),
        OID_BYTEA => Ok(Value::Blob(decode_pg_bytea_text(s)?)),
        OID_JSON | OID_JSONB => Ok(Value::Jsonb(dovetail_json::parse_json_to_djb(s, dict)?)),
        OID_TEXT_ARRAY => Ok(Value::Array(decode_pg_array_text(s, dict)?)),
        _ => {
            // Unspecified OID (0) or TEXT: keep as Text (DovetailDB auto-casts on INSERT/UPDATE/comparison!)
            Ok(Value::Text(s.to_owned()))
        }
    }
}

fn decode_pg_bytea_text(s: &str) -> dovetail_common::Result<Vec<u8>> {
    if let Some(hex) = s.strip_prefix("\\x").or_else(|| s.strip_prefix("\\X")) {
        if hex.len() % 2 != 0 {
            return Err(DovetailError::InvalidArgument(
                "Invalid hex bytea length".into(),
            ));
        }
        let mut out = Vec::with_capacity(hex.len() / 2);
        let bytes = hex.as_bytes();
        for i in (0..bytes.len()).step_by(2) {
            let pair = std::str::from_utf8(&bytes[i..i + 2]).unwrap();
            let v = u8::from_str_radix(pair, 16).map_err(|_| {
                DovetailError::InvalidArgument(format!("Invalid hex bytea byte '{}'", pair))
            })?;
            out.push(v);
        }
        Ok(out)
    } else {
        Ok(s.as_bytes().to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_data_row_matches_legacy_encoding_across_all_types_and_formats() {
        let dict = JsonKeyDict::new();
        let sample_json = dovetail_json::parse_json_to_djb(r#"{"k":42,"s":"tr_çğıöşü"}"#, &dict).unwrap();
        let sample_arr = dovetail_json::parse_json_to_djb(r#"["a","b c",null]"#, &dict).unwrap();
        let vals = vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Int64(0),
            Value::Int64(-1234567890123),
            Value::Int64(i64::MIN),
            Value::Int64(i64::MAX),
            Value::Int64(42),
            Value::Int64(32000),
            Value::Float64(3.25),
            Value::Float64(1.5),
            Value::Text("hello dünya".into()),
            Value::Blob(vec![0x00, 0xAB, 0xFF]),
            Value::Decimal(Decimal::parse_str("12345.6789").unwrap()),
            Value::Date(20000),
            Value::Time(45_296_123_456),
            Value::Timestamp(1_700_000_045),
            Value::TimestampTz(1_700_000_045),
            Value::Uuid([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]),
            Value::Jsonb(sample_json),
            Value::Array(sample_arr),
        ];

        for fmt in [0i16, 1i16] {
            let cols: Vec<PgColumnDesc> = vals
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let (mut oid, sz) = pg_type_info_for_value(v);
                    if i == 7 {
                        oid = OID_INT4;
                    } else if i == 8 {
                        oid = OID_INT2;
                    } else if i == 10 {
                        oid = OID_FLOAT4;
                    }
                    PgColumnDesc {
                        name: format!("c{}", i),
                        type_oid: oid,
                        type_size: sz,
                        format_code: fmt,
                    }
                })
                .collect();

            // Reference frame using encode_pg_value_with_oid
            let mut expected_payload = Vec::new();
            expected_payload.extend_from_slice(&(vals.len() as i16).to_be_bytes());
            for (idx, v) in vals.iter().enumerate() {
                if matches!(v, Value::Null) {
                    expected_payload.extend_from_slice(&(-1i32).to_be_bytes());
                } else {
                    let enc = encode_pg_value_with_oid(v, cols[idx].format_code, cols[idx].type_oid, &dict);
                    expected_payload.extend_from_slice(&(enc.len() as i32).to_be_bytes());
                    expected_payload.extend_from_slice(&enc);
                }
            }
            let mut expected_frame = Vec::new();
            write_msg(&mut expected_frame, b'D', &expected_payload).unwrap();

            // Zero-alloc frame
            let mut actual_frame = Vec::new();
            append_data_row(&mut actual_frame, vals.iter().map(Value::as_ref), &cols, &dict);

            assert_eq!(actual_frame, expected_frame, "DataRow mismatch for fmt={}", fmt);
        }
    }
}
