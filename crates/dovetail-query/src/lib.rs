//! Turns statements into plans with known types and runs them. See `docs/SQL_CORE.md`.

pub mod array;
pub mod cast;
pub mod eval;
mod exact;
pub mod func;
pub mod regex;
pub mod text;
pub mod value;
