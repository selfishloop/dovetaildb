use std::cell::RefCell;
use std::ffi::{c_char, c_int, CStr, CString};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use dovetail_common::{parse_hex_key_32, DovetailError, QueryCancelGuard, Result, Value};
use dovetail_db::{Connection, Database, DatabaseOptions, PreparedStatement, QueryResult, SqlRowCursor};
use dovetail_query::cast::value_text;
use dovetail_sql::Statement;
use dovetail_wal::SyncMode;

#[global_allocator]
static MEMORY: dovetail_common::memory::Memory = dovetail_common::memory::Memory;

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

fn c_text(text: impl Into<String>) -> CString {
    CString::new(text.into().replace('\0', " ")).unwrap()
}

struct LastError {
    message: CString,
    code: CString,
}

impl LastError {
    fn none() -> LastError {
        LastError { message: c_text(""), code: c_text("00000") }
    }

    fn of(e: &DovetailError) -> LastError {
        LastError { message: c_text(e.to_string()), code: c_text(e.sqlstate()) }
    }
}

thread_local! {
    /// Why this thread could not open a database: there is no handle then that could keep it.
    static OPEN_ERROR: RefCell<LastError> = RefCell::new(LastError::none());
}

/// Opaque C handle representing one connection to an open database.
pub struct DtDb {
    db: Arc<Database>,
    /// All connections to the database have this in common. The last one to go does the checkpoint.
    opened: Arc<()>,
    conn: Mutex<Conn>,
    /// Ends the current statement, see [`dt_cancel`].
    canceled: Arc<AtomicBool>,
    last_error: Mutex<LastError>,
}

impl DtDb {
    fn into_handle(db: Arc<Database>, opened: Arc<()>) -> *mut DtDb {
        let conn = Mutex::new(Conn { conn: Connection::new(db.clone()), is_aborted: false });
        Box::into_raw(Box::new(DtDb { db, opened, conn, canceled: Arc::default(), last_error: Mutex::new(LastError::none()) }))
    }

    /// To be kept while a new statement runs. What was canceled before does not count for it.
    fn start(&self) -> QueryCancelGuard {
        self.canceled.store(false, Ordering::Relaxed);
        self.go_on()
    }

    fn go_on(&self) -> QueryCancelGuard {
        QueryCancelGuard::enter(self.canceled.clone())
    }

    fn set_error(&self, e: &DovetailError) {
        *self.last_error.lock().unwrap() = LastError::of(e);
    }

    fn clear_error(&self) {
        *self.last_error.lock().unwrap() = LastError::none();
    }
}

fn not_utf8(what: &str) -> DovetailError {
    DovetailError::sql("22021", format!("{what} is not valid UTF-8"))
}

/// # Safety
/// `text` is null or a C string.
unsafe fn argument<'a>(text: *const c_char, what: &str) -> Result<&'a str> {
    if text.is_null() {
        return Err(DovetailError::sql("22004", format!("{what} is missing")));
    }
    CStr::from_ptr(text).to_str().map_err(|_| not_utf8(what))
}

/// Opens a database for its first connection.
unsafe fn open(path: *const c_char, options: Result<DatabaseOptions>, out_db: *mut *mut DtDb) -> c_int {
    if out_db.is_null() {
        return DT_ERR;
    }
    *out_db = ptr::null_mut();
    let result = argument(path, "the path").and_then(|path| Database::open(path, options?));
    let (code, error) = match result {
        Ok(db) => {
            *out_db = DtDb::into_handle(Arc::new(db), Arc::new(()));
            (DT_OK, LastError::none())
        }
        Err(e) => (DT_ERR, LastError::of(&e)),
    };
    OPEN_ERROR.with(|last| *last.borrow_mut() = error);
    code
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
    /// Filled when they are asked for.
    col_types_c: Vec<CString>,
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
    let options = argument(key_hex, "the key").and_then(parse_hex_key_32);
    open(path, options.map(|key| DatabaseOptions { encryption_key: Some(key), ..DatabaseOptions::default() }), out_db)
}

#[no_mangle]
pub unsafe extern "C" fn dt_open_with_options(
    path: *const c_char,
    buffer_pool_pages: usize,
    sync_full: c_int,
    out_db: *mut *mut DtDb,
) -> c_int {
    let options = DatabaseOptions {
        buffer_pool_pages: buffer_pool_pages.max(64),
        sync_mode: if sync_full != 0 { SyncMode::Full } else { SyncMode::Normal },
        ..DatabaseOptions::default()
    };
    open(path, Ok(options), out_db)
}

/// Another connection to the database of `db`, with transactions, settings and errors of its own.
#[no_mangle]
pub unsafe extern "C" fn dt_connect(db: *mut DtDb, out_db: *mut *mut DtDb) -> c_int {
    if out_db.is_null() {
        return DT_ERR;
    }
    *out_db = ptr::null_mut();
    if db.is_null() {
        return DT_ERR;
    }
    let handle = &*db;
    *out_db = DtDb::into_handle(handle.db.clone(), handle.opened.clone());
    DT_OK
}

#[no_mangle]
pub unsafe extern "C" fn dt_close(db: *mut DtDb) -> c_int {
    if db.is_null() {
        return DT_OK;
    }
    let DtDb { db, opened, conn, .. } = *Box::from_raw(db);
    // Rolls back what is open.
    drop(conn);
    if Arc::into_inner(opened).is_some() {
        let _ = db.checkpoint();
    }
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
            handle.set_error(&e);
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
            handle.set_error(&e);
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
            handle.set_error(&e);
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
            handle.set_error(&e);
            DT_ERR
        }
    }
}

/// Ends the current statement of the connection with the SQLSTATE 57014: one that runs, or whose rows are
/// being read. Has no effect if there is none. The only function that another thread may call meanwhile.
#[no_mangle]
pub unsafe extern "C" fn dt_cancel(db: *mut DtDb) -> c_int {
    if db.is_null() {
        return DT_ERR;
    }
    (*db).canceled.store(true, Ordering::Relaxed);
    DT_OK
}

/// Without a database: why the last one could not be opened on this thread.
#[no_mangle]
pub unsafe extern "C" fn dt_last_error(db: *mut DtDb) -> *const c_char {
    last_error(db, |e| e.message.as_ptr())
}

/// The SQLSTATE of `dt_last_error`, "00000" if there is none.
#[no_mangle]
pub unsafe extern "C" fn dt_last_sqlstate(db: *mut DtDb) -> *const c_char {
    last_error(db, |e| e.code.as_ptr())
}

unsafe fn last_error(db: *mut DtDb, part: impl Fn(&LastError) -> *const c_char) -> *const c_char {
    if db.is_null() {
        return OPEN_ERROR.with(|e| part(&e.borrow()));
    }
    part(&(*db).last_error.lock().unwrap())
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
        handle.set_error(&not_utf8("the statement"));
        return DT_ERR;
    };
    let mut conn = handle.conn.lock().unwrap();
    let _canceled = handle.start();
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
            handle.set_error(&e);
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
        handle.set_error(&not_utf8("the statement"));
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
                col_types_c: Vec::new(),
                row_text_cache: Vec::new(),
            });
            *out_stmt = Box::into_raw(stmt);
            DT_OK
        }
        Err(e) => {
            handle.conn.lock().unwrap().fail();
            handle.set_error(&e);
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
        (*(*stmt).owner).set_error(&not_utf8("the parameter"));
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
    let owner = &*s.owner;
    // Entered only where something runs, not for each row.
    let mut canceled = None;
    if s.cursor.is_none() {
        canceled = Some(owner.start());
        let cur_res = owner
            .conn
            .lock()
            .unwrap()
            .run(&s.prepared.stmt, |conn| conn.open_prepared_cursor(&s.prepared, &s.params));
        match cur_res {
            Ok(cur) => {
                if !s.col_names_c.iter().map(|c| c.as_bytes()).eq(cur.columns().iter().map(|c| c.as_bytes())) {
                    s.col_names_c = cur.columns().iter().map(|c| c_text(c.as_str())).collect();
                }
                s.col_types_c.clear();
                s.cursor = Some(cur);
                s.current_row = None;
            }
            Err(e) => {
                (*s.owner).set_error(&e);
                return DT_ERR;
            }
        }
    }

    let Some(ref mut cur) = s.cursor else {
        return DT_DONE;
    };
    if canceled.is_none() && !cur.has_next() {
        canceled = Some(owner.go_on());
    }
    let next = match owner.canceled.load(Ordering::Relaxed) {
        true => Err(DovetailError::QueryCanceled),
        false => cur.next_row(),
    };
    drop(canceled);
    match next {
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
            (*s.owner).set_error(&e);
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

/// The SQL type of a column as PostgreSQL's `format_type` writes it, such as `numeric(10,2)`.
#[no_mangle]
pub unsafe extern "C" fn dt_column_sql_type(stmt: *mut DtStmt, col_idx: c_int) -> *const c_char {
    let empty = EMPTY_CSTR.as_ptr() as *const c_char;
    if stmt.is_null() || col_idx < 0 {
        return empty;
    }
    let s = &mut *stmt;
    let Some(cursor) = &s.cursor else { return empty };
    if s.col_types_c.is_empty() {
        s.col_types_c = cursor.types().iter().map(|ty| c_text(ty.to_string())).collect();
    }
    s.col_types_c.get(col_idx as usize).map_or(empty, |name| name.as_ptr())
}

/// The number that PostgreSQL has for the type of a column, 0 if there is no such column.
#[no_mangle]
pub unsafe extern "C" fn dt_column_type_oid(stmt: *mut DtStmt, col_idx: c_int) -> u32 {
    if stmt.is_null() || col_idx < 0 {
        return 0;
    }
    let types = (*stmt).cursor.as_ref().map(|c| c.types()).unwrap_or_default();
    types.get(col_idx as usize).map_or(0, |ty| ty.oid() as u32)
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

    #[test]
    fn a_statement_can_be_canceled_from_another_thread() {
        let dir = std::env::temp_dir().join(format!("dovetail_ffi_cancel_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = CString::new(dir.join("c.dtdb").to_str().unwrap()).unwrap();
        // Would take minutes. The second one has some rows first, and then none for a long time.
        const LONG: &str = "SELECT count(*) FROM generate_series(1, 30000000000) g";
        const ROWS_FIRST: &str = "SELECT g FROM generate_series(1, 30000000000) g WHERE g <= 3000";
        unsafe {
            let mut db: *mut DtDb = ptr::null_mut();
            assert_eq!(dt_open(path.as_ptr(), &mut db), DT_OK);
            let state = || CStr::from_ptr(dt_last_sqlstate(db)).to_str().unwrap();
            let later = || {
                let db = db as usize;
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    dt_cancel(db as *mut DtDb)
                })
            };
            assert_eq!(both(db, "CREATE TABLE t (a INT)", false).0, DT_OK);
            for (sql, is_prepared) in [(LONG, false), (LONG, true), (ROWS_FIRST, true), ("INSERT INTO t SELECT g % 7 FROM generate_series(1, 30000000000) g", false)] {
                let other = later();
                assert_eq!(both(db, sql, is_prepared).0, DT_ERR, "{sql}");
                assert_eq!(state(), "57014", "{sql}");
                assert_eq!(other.join().unwrap(), DT_OK);
                // The next statement does not know of it.
                assert_eq!(both(db, "SELECT count(*) FROM t", is_prepared).0, DT_OK);
            }
            // Between two rows, also if the next ones are there already.
            let mut stmt: *mut DtStmt = ptr::null_mut();
            let sql = CString::new("SELECT g FROM generate_series(1, 100) g").unwrap();
            assert_eq!(dt_prepare(db, sql.as_ptr(), &mut stmt), DT_OK);
            assert_eq!((dt_step(stmt), dt_step(stmt)), (DT_ROW, DT_ROW));
            assert_eq!(dt_cancel(db), DT_OK);
            assert_eq!((dt_step(stmt), state()), (DT_ERR, "57014"));
            assert_eq!((dt_reset(stmt), dt_step(stmt), dt_column_int64(stmt, 0)), (DT_OK, DT_ROW, 1));
            assert_eq!(dt_finalize(stmt), DT_OK);
            // Nothing runs.
            assert_eq!(dt_cancel(db), DT_OK);
            assert_eq!(both(db, "INSERT INTO t VALUES (1)", false).0, DT_OK);
            // In a transaction it is an error like any other.
            assert_eq!(dt_begin(db), DT_OK);
            assert_eq!(both(db, "INSERT INTO t VALUES (2)", false).0, DT_OK);
            let other = later();
            assert_eq!(both(db, LONG, true).0, DT_ERR);
            other.join().unwrap();
            assert_eq!(both(db, "INSERT INTO t VALUES (3)", false).0, DT_ERR);
            assert_eq!(state(), "25P02");
            assert_eq!(dt_rollback(db), DT_OK);
            let sql = CString::new("SELECT count(*) FROM t").unwrap();
            assert_eq!(dt_prepare(db, sql.as_ptr(), &mut stmt), DT_OK);
            assert_eq!((dt_step(stmt), dt_column_int64(stmt, 0)), (DT_ROW, 1));
            assert_eq!(dt_finalize(stmt), DT_OK);
            assert_eq!(dt_cancel(ptr::null_mut()), DT_ERR);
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

    fn new_dir(name: &str) -> (std::path::PathBuf, CString) {
        let dir = std::env::temp_dir().join(format!("dovetail_ffi_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = CString::new(dir.join("a.dtdb").to_str().unwrap()).unwrap();
        (dir, path)
    }

    unsafe fn text(p: *const c_char) -> String {
        CStr::from_ptr(p).to_str().unwrap().to_owned()
    }

    /// The first value of a query, as text.
    unsafe fn value(db: *mut DtDb, sql: &str) -> String {
        let sql = CString::new(sql).unwrap();
        let mut stmt: *mut DtStmt = ptr::null_mut();
        assert_eq!(dt_prepare(db, sql.as_ptr(), &mut stmt), DT_OK);
        assert_eq!(dt_step(stmt), DT_ROW, "{}", text(dt_last_error(db)));
        let value = text(dt_column_text(stmt, 0, ptr::null_mut()));
        dt_finalize(stmt);
        value
    }

    #[test]
    fn several_connections_to_one_database() {
        let (dir, path) = new_dir("connections");
        unsafe {
            let (mut a, mut b): (*mut DtDb, *mut DtDb) = (ptr::null_mut(), ptr::null_mut());
            assert_eq!(dt_open(path.as_ptr(), &mut a), DT_OK);
            assert_eq!(dt_connect(a, &mut b), DT_OK);
            let run = |db, sql: &str| assert_eq!(both(db, sql, false), (DT_OK, String::new()), "{sql}");
            run(a, "CREATE TABLE t (id INT PRIMARY KEY)");
            // Transactions, settings and errors are not shared.
            assert_eq!(dt_begin(a), DT_OK);
            run(a, "INSERT INTO t VALUES (1)");
            run(a, "SET application_name = 'first'");
            assert_eq!((value(a, "SELECT count(*) FROM t"), value(b, "SELECT count(*) FROM t")), ("1".into(), "0".into()));
            assert_ne!(value(b, "SHOW application_name"), "first");
            assert_eq!(both(a, "SELECT 1/0", false).0, DT_ERR);
            assert_eq!(text(dt_last_sqlstate(a)), "22012");
            assert_eq!((text(dt_last_error(b)), text(dt_last_sqlstate(b))), (String::new(), "00000".into()));
            run(b, "INSERT INTO t VALUES (2)");
            assert_eq!(dt_rollback(a), DT_OK);
            assert_eq!(value(a, "SELECT string_agg(id::text, ',') FROM t"), "2");
            // The first one can go first, and what is open in it is undone.
            assert_eq!(dt_begin(a), DT_OK);
            run(a, "INSERT INTO t VALUES (3)");
            assert_eq!(dt_close(a), DT_OK);
            run(b, "INSERT INTO t VALUES (3)");
            // At the same time from several threads
            let threads: Vec<_> = (0..4)
                .map(|n| {
                    let mut c: *mut DtDb = ptr::null_mut();
                    assert_eq!(dt_connect(b, &mut c), DT_OK);
                    let c = c as usize;
                    std::thread::spawn(move || {
                        let c = c as *mut DtDb;
                        for i in 0..50 {
                            assert_eq!(both(c, &format!("INSERT INTO t VALUES ({})", 100 + n * 50 + i), true), (DT_OK, String::new()));
                        }
                        assert_eq!(dt_close(c), DT_OK);
                    })
                })
                .collect();
            threads.into_iter().for_each(|t| t.join().unwrap());
            assert_eq!(value(b, "SELECT count(*) FROM t"), "202");
            assert_eq!(dt_close(b), DT_OK);
            // Nobody holds the file anymore.
            assert_eq!(dt_open(path.as_ptr(), &mut a), DT_OK);
            assert_eq!(value(a, "SELECT count(*) FROM t"), "202");
            assert_eq!(dt_close(a), DT_OK);
            assert_eq!(dt_connect(ptr::null_mut(), &mut b), DT_ERR);
            assert!(b.is_null());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_have_an_sqlstate() {
        let (dir, path) = new_dir("sqlstate");
        unsafe {
            let mut db: *mut DtDb = ptr::null_mut();
            assert_eq!(dt_open(path.as_ptr(), &mut db), DT_OK);
            assert_eq!((text(dt_last_error(ptr::null_mut())), text(dt_last_sqlstate(ptr::null_mut()))), (String::new(), "00000".into()));
            both(db, "CREATE TABLE t (id INT PRIMARY KEY, n INT NOT NULL CHECK (n > 0), p INT REFERENCES t)", false);
            both(db, "INSERT INTO t VALUES (1, 1)", false);
            for is_prepared in [false, true] {
                for (sql, code) in [
                    ("INSERT INTO t VALUES (1, 1)", "23505"),
                    ("INSERT INTO t VALUES (2, NULL)", "23502"),
                    ("INSERT INTO t VALUES (2, -1)", "23514"),
                    ("INSERT INTO t VALUES (2, 1, 9)", "23503"),
                    ("SELEC 1", "42601"),
                    ("SELECT * FROM missing", "42P01"),
                    ("SELECT missing FROM t", "42703"),
                    ("SELECT 1/0", "22012"),
                ] {
                    let (result, message) = both(db, sql, is_prepared);
                    assert!(result == DT_ERR && !message.is_empty());
                    assert_eq!(text(dt_last_sqlstate(db)), code, "{sql}");
                }
                assert_eq!(both(db, "SELECT 1", is_prepared).0, DT_OK);
                assert_eq!(text(dt_last_sqlstate(db)), "00000");
            }
            assert_eq!(dt_exec(db, c"SELECT '\xff'".as_ptr(), ptr::null_mut()), DT_ERR);
            assert_eq!(text(dt_last_sqlstate(db)), "22021");
            // Without a handle: a second one for the same file, and a wrong key
            let mut other: *mut DtDb = ptr::null_mut();
            assert_eq!(dt_open(path.as_ptr(), &mut other), DT_ERR);
            assert!(other.is_null() && !text(dt_last_error(ptr::null_mut())).is_empty());
            assert_ne!(text(dt_last_sqlstate(ptr::null_mut())), "00000");
            assert_eq!(dt_open_encrypted(path.as_ptr(), c"12".as_ptr(), &mut other), DT_ERR);
            assert!(!text(dt_last_error(ptr::null_mut())).is_empty());
            assert_eq!(dt_close(db), DT_OK);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn columns_have_an_sql_type() {
        let (dir, path) = new_dir("types");
        unsafe {
            let mut db: *mut DtDb = ptr::null_mut();
            assert_eq!(dt_open(path.as_ptr(), &mut db), DT_OK);
            both(db, "CREATE TYPE mood AS ENUM ('ok', 'bad')", false);
            both(db, "CREATE TABLE t (a SMALLINT, b INT, c BIGINT, d NUMERIC(10,2), e VARCHAR(20), f DATE, g TIMESTAMP(3), h TIMESTAMPTZ, i UUID, j JSONB, k INT[], l BYTEA, m BOOL, n REAL, o mood)", false);
            let expected = [
                ("smallint", 21), ("integer", 23), ("bigint", 20), ("numeric(10,2)", 1700), ("character varying(20)", 1043), ("date", 1082),
                ("timestamp(3) without time zone", 1114), ("timestamp with time zone", 1184), ("uuid", 2950), ("jsonb", 3802),
                ("integer[]", 1007), ("bytea", 17), ("boolean", 16), ("real", 700),
            ];
            let mut stmt: *mut DtStmt = ptr::null_mut();
            assert_eq!(dt_prepare(db, c"SELECT * FROM t".as_ptr(), &mut stmt), DT_OK);
            assert_eq!((text(dt_column_sql_type(stmt, 0)), dt_column_type_oid(stmt, 0)), (String::new(), 0));
            // Also without a row
            assert_eq!(dt_step(stmt), DT_DONE);
            assert_eq!(dt_column_count(stmt), 15);
            for (i, (name, oid)) in expected.iter().enumerate() {
                assert_eq!((text(dt_column_sql_type(stmt, i as c_int)), dt_column_type_oid(stmt, i as c_int)), (name.to_string(), *oid));
            }
            assert_eq!(text(dt_column_sql_type(stmt, 14)), "mood");
            assert!(dt_column_type_oid(stmt, 14) >= 16384);
            for missing in [-1, 15] {
                assert_eq!((text(dt_column_sql_type(stmt, missing)), dt_column_type_oid(stmt, missing)), (String::new(), 0));
            }
            // A table that has changed meanwhile, with as many columns
            both(db, "ALTER TABLE t RENAME COLUMN a TO z", false);
            both(db, "ALTER TABLE t ALTER COLUMN z TYPE BIGINT", false);
            assert_eq!(dt_reset(stmt), DT_OK);
            assert_eq!(dt_step(stmt), DT_DONE);
            assert_eq!((text(dt_column_name(stmt, 0)), text(dt_column_sql_type(stmt, 0))), ("z".into(), "bigint".into()));
            assert_eq!(dt_finalize(stmt), DT_OK);
            // Dates go in as text and are compared as what the column is.
            both(db, "INSERT INTO t (f, g) VALUES ('2026-12-29', '2026-12-29 10:00:00.5')", false);
            assert_eq!(dt_prepare(db, c"SELECT count(*) FROM t WHERE f = $1 AND g > $2".as_ptr(), &mut stmt), DT_OK);
            for (i, s) in ["2026-12-29", "2026-12-29 09:59:59"].iter().enumerate() {
                assert_eq!(dt_bind_text(stmt, i as c_int + 1, s.as_ptr() as *const c_char, s.len()), DT_OK);
            }
            assert_eq!(dt_step(stmt), DT_ROW, "{}", text(dt_last_error(db)));
            assert_eq!(dt_column_int64(stmt, 0), 1);
            assert_eq!(dt_finalize(stmt), DT_OK);
            assert_eq!(dt_close(db), DT_OK);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
