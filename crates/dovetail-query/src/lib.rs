//! Turns statements into plans with known types and runs them. See `docs/SQL_CORE.md`.

pub mod analyze;
pub mod array;
pub mod by_index;
pub mod cast;
pub mod checks;
pub mod eval;
mod exact;
pub mod exec;
pub mod explain;
pub mod fulltext;
pub mod func;
pub mod optimize;
mod group;
mod join;
pub mod parallel;
pub mod plan;
pub mod profile;
pub mod regex;
pub mod search;
mod sort;
pub mod store;
pub mod text;
pub mod totals;
pub mod value;
mod window;
