use std::ffi::{c_char, c_int, CStr, CString};
use std::ptr;
use std::sync::{Arc, Mutex};

use dovetail_common::{parse_hex_key_32, DovetailError, Result, Value};
use dovetail_db::{Connection, Database, DatabaseOptions, PreparedStatement, QueryResult, SqlRowCursor};
use dovetail_query::cast::value_text;
use dovetail_sql::Statement;
use dovetail_wal::SyncMode;

pub const DT_OK: c_int = 0;
pub const DT_ERR: c_int = 1;
pub const DT_ROW: c_int = 100;
pub const DT_DONE: c_int = 101;

pub const DT_TYPE_NULL: c_int = 0;
pub const DT_TYPE_BOOL: c_int = 1;
pub const DT_TYPE_INT64: c_int = 2;
pub const DT_TYPE_DOUBLE: c_int = 3;
pub const DT_TYPE_TEXT: c_int = 4;
pub const DT_TYPE_BLOB: c_int = 5;
pub const DT_TYPE_JSONB: c_int = 6;

static VERSION_CSTR: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();
static EMPTY_CSTR: &[u8] = b"\0";

/// A connection whose open transaction accepts only its end after an error, as in PostgreSQL. Otherwise a
/// program that overlooks an error would commit a part of its changes.
struct Conn {
    conn: Connection,
    is_aborted: bool,
}

impl Conn {
    /// Runs `f`, whose first statement is `stmt`.
    fn run<R>(&mut self, stmt: &Statement, f: impl FnOnce(&mut Connection) -> Result<R>) -> Result<R> {
        let result = match self.check(stmt) {
            Ok(()) => f(&mut self.conn),
            Err(e) => Err(e),
        };
        self.is_aborted = result.is_err() && self.conn.in_transaction();
        result
    }

    fn check(&mut self, stmt: &Statement) -> Result<()> {
        match stmt {
            _ if !self.is_aborted => Ok(()),
            Statement::Rollback { .. } | Statement::RollbackToSavepoint(_) => Ok(()),
            Statement::Commit { .. } => self.commit(),
            _ => Err(DovetailError::sql(
                "25P02",
                "current transaction is aborted, commands ignored until end of transaction block",
            )),
        }
    }

    fn commit(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.is_aborted) {
            return self.conn.commit();
        }
        self.conn.rollback()?;
        Err(DovetailError::sql("25P02", "the transaction was rolled back because a statement in it has failed"))
    }

    fn rollback(&mut self) -> Result<()> {
        self.is_aborted = false;
        self.conn.rollback()
    }

    /// After an error outside of [`Conn::run`].
    fn fail(&mut self) {
        self.is_aborted = self.conn.in_transaction();
    }
}

/// Opaque C handle representing an open DovetailDB session (`Connection` + `Database`).
pub struct DtDb {
    db: Arc<Database>,
    conn: Mutex<Conn>,
    last_error: Mutex<CString>,
}

impl DtDb {
    fn set_error(&self, msg: impl Into<String>) {
        let cleaned = msg.into().replace('\0', " ");
        if let Ok(cs) = CString::new(cleaned) {
            *self.last_error.lock().unwrap() = cs;
        }
    }

    fn clear_error(&self) {
        *self.last_error.lock().unwrap() = CString::new("").unwrap();
    }
}

/// Opaque C handle representing a prepared SQL statement and its active streaming result cursor.
pub struct DtStmt {
    /// Never null
    owner: *mut DtDb,
    prepared: PreparedStatement,
    params: Vec<Value>,
    cursor: Option<SqlRowCursor>,
    current_row: Option<Vec<Value>>,
    col_names_c: Vec<CString>,
    row_text_cache: Vec<Option<CString>>,
}

impl DtStmt {
    fn format_col_text(&mut self, col_idx: usize) -> Option<&CString> {
        let row = self.current_row.as_ref()?;
        if col_idx >= row.len() {
            return None;
        }
        if self.row_text_cache.len() < row.len() {
            self.row_text_cache.resize(row.len(), None);
        }
        if self.row_text_cache[col_idx].is_none() {
            let text = match &row[col_idx] {
                Value::Null | Value::Blob(_) => return None,
                Value::Bool(b) => b.to_string(),
                Value::Text(s) => s.clone(),
                value => {
                    let ty = self.cursor.as_ref()?.types().get(col_idx)?;
                    // SAFETY: A statement must not be used after its database is closed.
                    let mut conn = unsafe { &*self.owner }.conn.lock().unwrap();
                    conn.conn.with_names(|names| Ok(value_text(value, ty, names))).ok()?
                }
            };
            let opt = CString::new(text.replace('\0', " ")).ok();
            self.row_text_cache[col_idx] = opt;
        }
        self.row_text_cache[col_idx].as_ref()
    }
}

#[no_mangle]
pub extern "C" fn dt_version() -> *const c_char {
    VERSION_CSTR.as_ptr() as *const c_char
}

#[no_mangle]
pub unsafe extern "C" fn dt_open(path: *const c_char, out_db: *mut *mut DtDb) -> c_int {
    dt_open_with_options(path, 4096, 1, out_db)
}

#[no_mangle]
pub unsafe extern "C" fn dt_open_encrypted(
    path: *const c_char,
    key_hex: *const c_char,
    out_db: *mut *mut DtDb,
) -> c_int {
    if path.is_null() || key_hex.is_null() || out_db.is_null() {
        return DT_ERR;
    }
    *out_db = ptr::null_mut();
    let Ok(path_str) = CStr::from_ptr(path).to_str() else {
        return DT_ERR;
    };
    let Ok(hex_str) = CStr::from_ptr(key_hex).to_str() else {
        return DT_ERR;
    };
    let Ok(key) = parse_hex_key_32(hex_str) else {
        return DT_ERR;
    };
    let opts = DatabaseOptions {
        encryption_key: Some(key),
        ..DatabaseOptions::default()
    };
    match Database::open(path_str, opts) {
        Ok(db) => {
            let db_arc = Arc::new(db);
            let conn = Connection::new(db_arc.clone());
            let handle = Box::new(DtDb {
                db: db_arc,
                conn: Mutex::new(Conn { conn, is_aborted: false }),
                last_error: Mutex::new(CString::new("").unwrap()),
            });
            *out_db = Box::into_raw(handle);
            DT_OK
        }
        Err(_) => DT_ERR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_open_with_options(
    path: *const c_char,
    buffer_pool_pages: usize,
    sync_full: c_int,
    out_db: *mut *mut DtDb,
) -> c_int {
    if path.is_null() || out_db.is_null() {
        return DT_ERR;
    }
    *out_db = ptr::null_mut();
    let Ok(path_str) = CStr::from_ptr(path).to_str() else {
        return DT_ERR;
    };

    let opts = DatabaseOptions {
        buffer_pool_pages: buffer_pool_pages.max(64),
        sync_mode: if sync_full != 0 {
            SyncMode::Full
        } else {
            SyncMode::Normal
        },
        ..DatabaseOptions::default()
    };

    match Database::open(path_str, opts) {
        Ok(db) => {
            let db_arc = Arc::new(db);
            let conn = Connection::new(db_arc.clone());
            let handle = Box::new(DtDb {
                db: db_arc,
                conn: Mutex::new(Conn { conn, is_aborted: false }),
                last_error: Mutex::new(CString::new("").unwrap()),
            });
            *out_db = Box::into_raw(handle);
            DT_OK
        }
        Err(_) => DT_ERR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_close(db: *mut DtDb) -> c_int {
    if db.is_null() {
        return DT_OK;
    }
    let handle = Box::from_raw(db);
    let _ = handle.db.checkpoint();
    drop(handle);
    DT_OK
}

#[no_mangle]
pub unsafe extern "C" fn dt_checkpoint(db: *mut DtDb) -> c_int {
    if db.is_null() {
        return DT_ERR;
    }
    let handle = &*db;
    match handle.db.checkpoint() {
        Ok(()) => {
            handle.clear_error();
            DT_OK
        }
        Err(e) => {
            handle.set_error(e.to_string());
            DT_ERR
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_begin(db: *mut DtDb) -> c_int {
    if db.is_null() {
        return DT_ERR;
    }
    let handle = &*db;
    match handle.conn.lock().unwrap().conn.begin() {
        Ok(()) => {
            handle.clear_error();
            DT_OK
        }
        Err(e) => {
            handle.set_error(e.to_string());
            DT_ERR
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_commit(db: *mut DtDb) -> c_int {
    if db.is_null() {
        return DT_ERR;
    }
    let handle = &*db;
    match handle.conn.lock().unwrap().commit() {
        Ok(()) => {
            handle.clear_error();
            DT_OK
        }
        Err(e) => {
            handle.set_error(e.to_string());
            DT_ERR
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_rollback(db: *mut DtDb) -> c_int {
    if db.is_null() {
        return DT_ERR;
    }
    let handle = &*db;
    match handle.conn.lock().unwrap().rollback() {
        Ok(()) => {
            handle.clear_error();
            DT_OK
        }
        Err(e) => {
            handle.set_error(e.to_string());
            DT_ERR
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_last_error(db: *mut DtDb) -> *const c_char {
    if db.is_null() {
        return EMPTY_CSTR.as_ptr() as *const c_char;
    }
    let handle = &*db;
    let guard = handle.last_error.lock().unwrap();
    guard.as_ptr()
}

#[no_mangle]
pub unsafe extern "C" fn dt_exec(
    db: *mut DtDb,
    sql: *const c_char,
    out_rows_affected: *mut u64,
) -> c_int {
    if db.is_null() || sql.is_null() {
        return DT_ERR;
    }
    let handle = &*db;
    let Ok(sql_str) = CStr::from_ptr(sql).to_str() else {
        handle.set_error("Invalid UTF-8 SQL string");
        return DT_ERR;
    };
    let mut conn = handle.conn.lock().unwrap();
    let result = match PreparedStatement::parse(sql_str) {
        Ok(Some(prepared)) => conn.run(&prepared.stmt, |conn| conn.execute_prepared(&prepared, &[])),
        Ok(None) => Ok(QueryResult::empty(0)),
        Err(e) => {
            conn.fail();
            Err(e)
        }
    };
    match result {
        Ok(res) => {
            handle.clear_error();
            if !out_rows_affected.is_null() {
                *out_rows_affected = res.rows_affected;
            }
            DT_OK
        }
        Err(e) => {
            handle.set_error(e.to_string());
            DT_ERR
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_prepare(
    db: *mut DtDb,
    sql: *const c_char,
    out_stmt: *mut *mut DtStmt,
) -> c_int {
    if db.is_null() || sql.is_null() || out_stmt.is_null() {
        return DT_ERR;
    }
    *out_stmt = ptr::null_mut();
    let handle = &*db;
    let Ok(sql_str) = CStr::from_ptr(sql).to_str() else {
        handle.set_error("Invalid UTF-8 SQL string");
        return DT_ERR;
    };
    match handle.db.prepare(sql_str) {
        Ok(prepared) => {
            handle.clear_error();
            let stmt = Box::new(DtStmt {
                owner: db,
                prepared,
                params: Vec::new(),
                cursor: None,
                current_row: None,
                col_names_c: Vec::new(),
                row_text_cache: Vec::new(),
            });
            *out_stmt = Box::into_raw(stmt);
            DT_OK
        }
        Err(e) => {
            handle.conn.lock().unwrap().fail();
            handle.set_error(e.to_string());
            DT_ERR
        }
    }
}

fn ensure_param_slot(stmt: &mut DtStmt, index_1based: c_int) -> Option<&mut Value> {
    if index_1based <= 0 {
        return None;
    }
    let idx = (index_1based - 1) as usize;
    if stmt.params.len() <= idx {
        stmt.params.resize(idx + 1, Value::Null);
    }
    Some(&mut stmt.params[idx])
}

#[no_mangle]
pub unsafe extern "C" fn dt_bind_null(stmt: *mut DtStmt, index_1based: c_int) -> c_int {
    if stmt.is_null() {
        return DT_ERR;
    }
    match ensure_param_slot(&mut *stmt, index_1based) {
        Some(slot) => {
            *slot = Value::Null;
            DT_OK
        }
        None => DT_ERR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_bind_bool(stmt: *mut DtStmt, index_1based: c_int, val: c_int) -> c_int {
    if stmt.is_null() {
        return DT_ERR;
    }
    match ensure_param_slot(&mut *stmt, index_1based) {
        Some(slot) => {
            *slot = Value::Bool(val != 0);
            DT_OK
        }
        None => DT_ERR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_bind_int64(stmt: *mut DtStmt, index_1based: c_int, val: i64) -> c_int {
    if stmt.is_null() {
        return DT_ERR;
    }
    match ensure_param_slot(&mut *stmt, index_1based) {
        Some(slot) => {
            *slot = Value::Int64(val);
            DT_OK
        }
        None => DT_ERR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_bind_double(
    stmt: *mut DtStmt,
    index_1based: c_int,
    val: f64,
) -> c_int {
    if stmt.is_null() {
        return DT_ERR;
    }
    match ensure_param_slot(&mut *stmt, index_1based) {
        Some(slot) => {
            *slot = Value::Float64(val);
            DT_OK
        }
        None => DT_ERR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_bind_text(
    stmt: *mut DtStmt,
    index_1based: c_int,
    utf8: *const c_char,
    len: usize,
) -> c_int {
    if stmt.is_null() || utf8.is_null() {
        return DT_ERR;
    }
    let slice = std::slice::from_raw_parts(utf8 as *const u8, len);
    let Ok(text) = std::str::from_utf8(slice) else {
        return DT_ERR;
    };
    match ensure_param_slot(&mut *stmt, index_1based) {
        Some(slot) => {
            *slot = Value::Text(text.to_owned());
            DT_OK
        }
        None => DT_ERR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_bind_blob(
    stmt: *mut DtStmt,
    index_1based: c_int,
    data: *const u8,
    len: usize,
) -> c_int {
    if stmt.is_null() || (data.is_null() && len > 0) {
        return DT_ERR;
    }
    let bytes = if len == 0 {
        Vec::new()
    } else {
        std::slice::from_raw_parts(data, len).to_vec()
    };
    match ensure_param_slot(&mut *stmt, index_1based) {
        Some(slot) => {
            *slot = Value::Blob(bytes);
            DT_OK
        }
        None => DT_ERR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_step(stmt: *mut DtStmt) -> c_int {
    if stmt.is_null() {
        return DT_ERR;
    }
    let s = &mut *stmt;
    if s.cursor.is_none() {
        let cur_res = (*s.owner)
            .conn
            .lock()
            .unwrap()
            .run(&s.prepared.stmt, |conn| conn.open_prepared_cursor(&s.prepared, &s.params));
        match cur_res {
            Ok(cur) => {
                if s.col_names_c.len() != cur.columns().len() {
                    s.col_names_c = cur
                        .columns()
                        .iter()
                        .map(|c| CString::new(c.replace('\0', " ")).unwrap())
                        .collect();
                }
                s.cursor = Some(cur);
                s.current_row = None;
            }
            Err(e) => {
                (*s.owner).set_error(e.to_string());
                return DT_ERR;
            }
        }
    }

    let Some(ref mut cur) = s.cursor else {
        return DT_DONE;
    };
    match cur.next_row() {
        Ok(Some(row)) => {
            s.current_row = Some(row);
            for slot in &mut s.row_text_cache {
                *slot = None;
            }
            DT_ROW
        }
        Ok(None) => {
            s.current_row = None;
            s.row_text_cache.clear();
            DT_DONE
        }
        Err(e) => {
            s.current_row = None;
            s.row_text_cache.clear();
            (*s.owner).conn.lock().unwrap().fail();
            (*s.owner).set_error(e.to_string());
            DT_ERR
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_reset(stmt: *mut DtStmt) -> c_int {
    if stmt.is_null() {
        return DT_ERR;
    }
    let s = &mut *stmt;
    s.cursor = None;
    s.current_row = None;
    s.row_text_cache.clear();
    DT_OK
}

#[no_mangle]
pub unsafe extern "C" fn dt_finalize(stmt: *mut DtStmt) -> c_int {
    if stmt.is_null() {
        return DT_OK;
    }
    drop(Box::from_raw(stmt));
    DT_OK
}

#[no_mangle]
pub unsafe extern "C" fn dt_column_count(stmt: *mut DtStmt) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    (*stmt)
        .cursor
        .as_ref()
        .map(|c| c.columns().len() as c_int)
        .unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn dt_column_name(stmt: *mut DtStmt, col_idx: c_int) -> *const c_char {
    if stmt.is_null() || col_idx < 0 {
        return EMPTY_CSTR.as_ptr() as *const c_char;
    }
    let s = &*stmt;
    s.col_names_c
        .get(col_idx as usize)
        .map(|c| c.as_ptr())
        .unwrap_or(EMPTY_CSTR.as_ptr() as *const c_char)
}

fn current_value(stmt: &DtStmt, col_idx: c_int) -> Option<&Value> {
    if col_idx < 0 {
        return None;
    }
    stmt.current_row.as_ref()?.get(col_idx as usize)
}

#[no_mangle]
pub unsafe extern "C" fn dt_column_type(stmt: *mut DtStmt, col_idx: c_int) -> c_int {
    if stmt.is_null() {
        return DT_TYPE_NULL;
    }
    match current_value(&*stmt, col_idx) {
        Some(Value::Bool(_)) => DT_TYPE_BOOL,
        Some(Value::Int64(_)) | Some(Value::Timestamp(_)) | Some(Value::TimestampTz(_)) => {
            DT_TYPE_INT64
        }
        Some(Value::Float64(_)) => DT_TYPE_DOUBLE,
        Some(Value::Text(_))
        | Some(Value::Decimal(_))
        | Some(Value::Date(_))
        | Some(Value::Time(_))
        | Some(Value::Interval(_))
        | Some(Value::Array(_))
        | Some(Value::Uuid(_)) => DT_TYPE_TEXT,
        Some(Value::Blob(_)) => DT_TYPE_BLOB,
        Some(Value::Jsonb(_)) => DT_TYPE_JSONB,
        _ => DT_TYPE_NULL,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_column_is_null(stmt: *mut DtStmt, col_idx: c_int) -> c_int {
    if stmt.is_null() {
        return 1;
    }
    match current_value(&*stmt, col_idx) {
        Some(Value::Null) | None => 1,
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_column_int64(stmt: *mut DtStmt, col_idx: c_int) -> i64 {
    if stmt.is_null() {
        return 0;
    }
    match current_value(&*stmt, col_idx) {
        Some(Value::Int64(n)) | Some(Value::Time(n)) => *n,
        // Whole seconds. Infinity stays the largest or smallest number.
        Some(Value::Timestamp(n)) | Some(Value::TimestampTz(n)) => match *n {
            i64::MAX | i64::MIN => *n,
            n => n.div_euclid(1_000_000),
        },
        Some(Value::Date(d)) => *d as i64,
        Some(Value::Float64(f)) => *f as i64,
        Some(Value::Bool(b)) => *b as i64,
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_column_double(stmt: *mut DtStmt, col_idx: c_int) -> f64 {
    if stmt.is_null() {
        return 0.0;
    }
    match current_value(&*stmt, col_idx) {
        Some(Value::Float64(f)) => *f,
        Some(Value::Decimal(d)) => d.to_f64(),
        Some(Value::Int64(n)) => *n as f64,
        // Seconds with their fraction, exact to the microsecond for some centuries around today.
        Some(Value::Timestamp(n)) | Some(Value::TimestampTz(n)) => match *n {
            i64::MAX => f64::INFINITY,
            i64::MIN => f64::NEG_INFINITY,
            n => n as f64 / 1e6,
        },
        _ => 0.0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_column_text(
    stmt: *mut DtStmt,
    col_idx: c_int,
    out_len: *mut usize,
) -> *const c_char {
    if stmt.is_null() || col_idx < 0 {
        if !out_len.is_null() {
            *out_len = 0;
        }
        return ptr::null();
    }
    let s = &mut *stmt;
    if let Some(cs) = s.format_col_text(col_idx as usize) {
        if !out_len.is_null() {
            *out_len = cs.as_bytes().len();
        }
        cs.as_ptr()
    } else {
        if !out_len.is_null() {
            *out_len = 0;
        }
        ptr::null()
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_column_blob(
    stmt: *mut DtStmt,
    col_idx: c_int,
    out_len: *mut usize,
) -> *const u8 {
    if stmt.is_null() || col_idx < 0 {
        if !out_len.is_null() {
            *out_len = 0;
        }
        return ptr::null();
    }
    match current_value(&*stmt, col_idx) {
        Some(Value::Blob(b)) | Some(Value::Jsonb(b)) => {
            if !out_len.is_null() {
                *out_len = b.len();
            }
            b.as_ptr()
        }
        Some(Value::Uuid(u)) => {
            if !out_len.is_null() {
                *out_len = 16;
            }
            u.as_ptr()
        }
        Some(Value::Text(s)) => {
            if !out_len.is_null() {
                *out_len = s.len();
            }
            s.as_ptr()
        }
        _ => {
            if !out_len.is_null() {
                *out_len = 0;
            }
            ptr::null()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn dt_rows_affected(stmt: *mut DtStmt) -> u64 {
    if stmt.is_null() {
        return 0;
    }
    (*stmt)
        .cursor
        .as_ref()
        .map(|c| c.rows_affected())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_timestamp_contract_unix_seconds_and_iso_text() {
        let dir = std::env::temp_dir().join(format!("dovetail_ffi_ts_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("ts.dtdb");
        let path_c = CString::new(db_path.to_str().unwrap()).unwrap();
        unsafe {
            let mut db: *mut DtDb = ptr::null_mut();
            assert_eq!(dt_open(path_c.as_ptr(), &mut db), DT_OK);
            let ddl = CString::new("CREATE TABLE t (id BIGINT PRIMARY KEY, ts TIMESTAMP, tstz TIMESTAMPTZ)").unwrap();
            assert_eq!(dt_exec(db, ddl.as_ptr(), ptr::null_mut()), DT_OK);
            let ins = CString::new(
                "INSERT INTO t VALUES (1, '2026-06-15 12:34:56', '2026-06-15 15:34:56+03:00')",
            )
            .unwrap();
            assert_eq!(dt_exec(db, ins.as_ptr(), ptr::null_mut()), DT_OK);
            let sel = CString::new("SELECT ts, tstz FROM t WHERE id = 1").unwrap();
            let mut stmt: *mut DtStmt = ptr::null_mut();
            assert_eq!(dt_prepare(db, sel.as_ptr(), &mut stmt), DT_OK);
            assert_eq!(dt_step(stmt), DT_ROW);
            assert_eq!(dt_column_type(stmt, 0), DT_TYPE_INT64);
            assert_eq!(dt_column_type(stmt, 1), DT_TYPE_INT64);
            // Exact Unix epoch seconds for 2026-06-15 12:34:56 UTC
            assert_eq!(dt_column_int64(stmt, 0), 1_781_526_896);
            assert_eq!(dt_column_int64(stmt, 1), 1_781_526_896);
            let mut len0 = 0usize;
            let s0 = CStr::from_ptr(dt_column_text(stmt, 0, &mut len0)).to_str().unwrap();
            assert_eq!(s0, "2026-06-15 12:34:56");
            assert_eq!(len0, s0.len());
            let mut len1 = 0usize;
            let s1 = CStr::from_ptr(dt_column_text(stmt, 1, &mut len1)).to_str().unwrap();
            assert_eq!(s1, "2026-06-15 12:34:56+00");
            assert_eq!(len1, s1.len());
            assert_eq!(dt_finalize(stmt), DT_OK);

            // The fraction is in the text and in the double, not in the whole seconds.
            let sel = CString::new("SELECT TIMESTAMP '2026-06-15 12:34:56.123456', TIMESTAMP '1969-12-31 23:59:59.75', '-infinity'::timestamptz").unwrap();
            assert_eq!(dt_prepare(db, sel.as_ptr(), &mut stmt), DT_OK);
            assert_eq!(dt_step(stmt), DT_ROW);
            assert_eq!(dt_column_int64(stmt, 0), 1_781_526_896);
            assert_eq!(dt_column_double(stmt, 0), 1_781_526_896.123456);
            assert_eq!(CStr::from_ptr(dt_column_text(stmt, 0, ptr::null_mut())).to_str().unwrap(), "2026-06-15 12:34:56.123456");
            assert_eq!((dt_column_int64(stmt, 1), dt_column_double(stmt, 1)), (-1, -0.25));
            assert_eq!(dt_column_double(stmt, 2), f64::NEG_INFINITY);
            assert_eq!(dt_finalize(stmt), DT_OK);
            assert_eq!(dt_close(db), DT_OK);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs the statement in both ways and gives the code and the message.
    unsafe fn both(db: *mut DtDb, sql: &str, is_prepared: bool) -> (c_int, String) {
        let sql = CString::new(sql).unwrap();
        let mut code;
        if is_prepared {
            let mut stmt: *mut DtStmt = ptr::null_mut();
            code = dt_prepare(db, sql.as_ptr(), &mut stmt);
            while code == DT_OK || code == DT_ROW {
                code = dt_step(stmt);
            }
            if code == DT_DONE {
                code = DT_OK;
            }
            dt_finalize(stmt);
        } else {
            code = dt_exec(db, sql.as_ptr(), ptr::null_mut());
        }
        (code, CStr::from_ptr(dt_last_error(db)).to_str().unwrap().to_owned())
    }

    #[test]
    fn a_transaction_with_an_error_is_not_committed() {
        let dir = std::env::temp_dir().join(format!("dovetail_ffi_abort_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = CString::new(dir.join("a.dtdb").to_str().unwrap()).unwrap();
        unsafe {
            let mut db: *mut DtDb = ptr::null_mut();
            assert_eq!(dt_open(path.as_ptr(), &mut db), DT_OK);
            for is_prepared in [false, true] {
                let ok = |sql: &str| assert_eq!(both(db, sql, is_prepared), (DT_OK, String::new()), "{sql}");
                let fails = |sql: &str, text: &str| {
                    let (code, message) = both(db, sql, is_prepared);
                    assert!(code == DT_ERR && message.contains(text), "{sql}: {code} {message}");
                };
                // Division by zero unless the table has exactly these rows
                let has = |ids: &str| ok(&format!("SELECT 1 / (coalesce(string_agg(id::text, ',' ORDER BY id), '') = '{ids}')::int FROM t"));
                ok("DROP TABLE IF EXISTS t");
                ok("CREATE TABLE t (id INT PRIMARY KEY)");
                ok("INSERT INTO t VALUES (1)");
                // An error of a statement, of a missing table, and of the syntax
                for bad in ["INSERT INTO t VALUES (1)", "SELECT * FROM missing", "SELEC 1"] {
                    assert_eq!(dt_begin(db), DT_OK);
                    ok("INSERT INTO t VALUES (2)");
                    fails(bad, "");
                    fails("INSERT INTO t VALUES (3)", "aborted");
                    fails("SELECT 1", "aborted");
                    assert_eq!(dt_commit(db), DT_ERR);
                    assert!(CStr::from_ptr(dt_last_error(db)).to_str().unwrap().contains("rolled back"));
                    has("1");
                    assert_eq!(dt_begin(db), DT_OK);
                    ok("INSERT INTO t VALUES (2)");
                    fails(bad, "");
                    assert_eq!(dt_rollback(db), DT_OK);
                    has("1");
                }
                // The same with SQL
                ok("BEGIN");
                ok("INSERT INTO t VALUES (2)");
                fails("INSERT INTO t VALUES (1)", "");
                fails("COMMIT", "rolled back");
                ok("BEGIN");
                fails("INSERT INTO t VALUES (1)", "");
                ok("ROLLBACK");
                has("1");
                // Back to a savepoint
                ok("BEGIN");
                ok("INSERT INTO t VALUES (2)");
                ok("SAVEPOINT a");
                ok("INSERT INTO t VALUES (3)");
                fails("INSERT INTO t VALUES (1)", "");
                fails("ROLLBACK TO SAVEPOINT b", "");
                fails("SELECT 1", "aborted");
                ok("ROLLBACK TO SAVEPOINT a");
                ok("INSERT INTO t VALUES (4)");
                ok("COMMIT");
                has("1,2,4");
                // Without a transaction an error has no effect on what follows.
                fails("INSERT INTO t VALUES (1)", "");
                ok("INSERT INTO t VALUES (5)");
                has("1,2,4,5");
            }
            assert_eq!(dt_close(db), DT_OK);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
