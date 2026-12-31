use std::cell::Cell;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Unified error type for DovetailDB across storage, WAL, transaction, and SQL layers.
#[derive(Debug)]
pub enum DovetailError {
    Io(io::Error),
    Corruption(String),
    PageFull { page_id: u32 },
    KeyNotFound,
    DuplicateKey,
    BufferPoolFull,
    InvalidSchema(String),
    TypeMismatch { expected: String, actual: String },
    OutOfBounds(String),
    WalError(String),
    TxnAborted(String),
    InvalidArgument(String),
    QueryCanceled,
    /// The definition of a table has changed since the statement was planned.
    StalePlan,
    /// An error in a statement or its data, with the SQLSTATE that PostgreSQL uses for it.
    Sql { code: &'static str, message: String },
    /// Like `Sql`, with an advice what to do instead.
    Hinted { code: &'static str, message: String, hint: String },
    /// A row does not follow a constraint.
    Violation(Box<Violation>),
}

/// What clients want to know about a violated constraint besides the message.
#[derive(Debug, Default, Clone)]
pub struct Violation {
    pub code: &'static str,
    pub message: String,
    pub detail: String,
    pub table: String,
    /// Only for NOT NULL.
    pub column: String,
    /// Empty for NOT NULL.
    pub constraint: String,
}

impl DovetailError {
    pub fn sql(code: &'static str, message: impl Into<String>) -> Self {
        DovetailError::Sql { code, message: message.into() }
    }

    pub fn syntax(message: impl Into<String>) -> Self {
        Self::sql("42601", message)
    }

    pub fn unsupported(what: impl fmt::Display) -> Self {
        Self::sql("0A000", format!("{what} is not supported"))
    }

    /// What to do instead, if something is known.
    pub fn hint(&self) -> Option<&str> {
        match self {
            DovetailError::Hinted { hint, .. } => Some(hint),
            _ => None,
        }
    }

    /// The SQLSTATE for clients.
    pub fn sqlstate(&self) -> &'static str {
        match self {
            DovetailError::Sql { code, .. } | DovetailError::Hinted { code, .. } => code,
            DovetailError::Violation(v) => v.code,
            DovetailError::QueryCanceled => "57014",
            DovetailError::DuplicateKey => "23505",
            DovetailError::TxnAborted(_) | DovetailError::StalePlan => "40001",
            DovetailError::Io(_) => "58030",
            DovetailError::Corruption(_) => "XX001",
            _ => "XX000",
        }
    }
}

impl fmt::Display for DovetailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DovetailError::Io(e) => write!(f, "I/O error: {}", e),
            DovetailError::Corruption(msg) => write!(f, "Data corruption: {}", msg),
            DovetailError::PageFull { page_id } => write!(f, "Page {} is full", page_id),
            DovetailError::KeyNotFound => write!(f, "Key not found"),
            DovetailError::DuplicateKey => write!(f, "Duplicate key"),
            DovetailError::BufferPoolFull => write!(f, "Buffer pool has no evictable frames"),
            DovetailError::InvalidSchema(msg) => write!(f, "Invalid schema: {}", msg),
            DovetailError::TypeMismatch { expected, actual } => {
                write!(f, "Type mismatch: expected {}, got {}", expected, actual)
            }
            DovetailError::OutOfBounds(msg) => write!(f, "Out of bounds: {}", msg),
            DovetailError::WalError(msg) => write!(f, "WAL error: {}", msg),
            DovetailError::TxnAborted(msg) => write!(f, "Transaction aborted: {}", msg),
            DovetailError::InvalidArgument(msg) => write!(f, "Invalid argument: {}", msg),
            DovetailError::Sql { message, .. } | DovetailError::Hinted { message, .. } => f.write_str(message),
            DovetailError::Violation(v) => f.write_str(&v.message),
            DovetailError::StalePlan => {
                write!(f, "could not serialize access due to a concurrent schema change")
            }
            DovetailError::QueryCanceled => {
                write!(f, "canceling statement due to user request")
            }
        }
    }
}

impl std::error::Error for DovetailError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DovetailError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for DovetailError {
    fn from(err: io::Error) -> Self {
        DovetailError::Io(err)
    }
}

pub type Result<T> = std::result::Result<T, DovetailError>;

thread_local! {
    static ACTIVE_CANCEL_FLAG: Cell<*const AtomicBool> = const { Cell::new(std::ptr::null()) };
}

/// RAII guard binding a session's cancel flag to the current worker thread for query execution.
pub struct QueryCancelGuard {
    _keep_alive: Arc<AtomicBool>,
    prev: *const AtomicBool,
}

impl QueryCancelGuard {
    pub fn enter(flag: Arc<AtomicBool>) -> Self {
        let ptr = Arc::as_ptr(&flag);
        let prev = ACTIVE_CANCEL_FLAG.with(|c| c.replace(ptr));
        Self {
            _keep_alive: flag,
            prev,
        }
    }
}

impl QueryCancelGuard {
    /// The flag of this thread, for another one that goes on with its work.
    pub fn current() -> Option<Arc<AtomicBool>> {
        let ptr = ACTIVE_CANCEL_FLAG.with(Cell::get);
        if ptr.is_null() {
            return None;
        }
        // SAFETY: The pointer comes from an `Arc` that the guard of this thread keeps alive.
        unsafe {
            Arc::increment_strong_count(ptr);
            Some(Arc::from_raw(ptr))
        }
    }
}

impl Drop for QueryCancelGuard {
    fn drop(&mut self) {
        ACTIVE_CANCEL_FLAG.with(|c| c.set(self.prev));
    }
}

/// Fast cooperative query cancellation check for tight executor loops (zero cost when unbound).
#[inline]
pub fn check_query_canceled() -> Result<()> {
    let canceled = ACTIVE_CANCEL_FLAG.with(|c| {
        let ptr = c.get();
        if ptr.is_null() {
            false
        } else {
            unsafe { (*ptr).load(Ordering::Relaxed) }
        }
    });
    if canceled {
        Err(DovetailError::QueryCanceled)
    } else {
        Ok(())
    }
}
