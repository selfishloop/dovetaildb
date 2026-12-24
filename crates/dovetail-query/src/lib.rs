//! Turns statements into plans with known types and runs them. See `docs/SQL_CORE.md`.

pub mod analyze;
pub mod array;
pub mod cast;
pub mod eval;
mod exact;
pub mod exec;
pub mod fulltext;
pub mod func;
pub mod optimize;
mod parallel;
pub mod plan;
pub mod regex;
pub mod search;
pub mod text;
pub mod value;
mod window;
