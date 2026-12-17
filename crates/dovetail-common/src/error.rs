use std::fmt;
use std::io;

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
