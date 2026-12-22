//! Deterministic crash-injection failpoints for storage/WAL/recovery testing.
//!
//! Compiled **ONLY** when the opt-in `failpoints` Cargo feature is enabled.
//! In default / production builds every hook compiles down to an empty `#[inline(always)]` no-op
//! with zero runtime overhead and zero binary footprint.

#[cfg(feature = "failpoints")]
#[inline]
pub fn is_armed(name: &str) -> bool {
    if let Ok(target) = std::env::var("DOVETAIL_FAILPOINT") {
        if target == name {
            return true;
        }
    }
    false
}

#[cfg(not(feature = "failpoints"))]
#[inline(always)]
pub fn is_armed(_name: &str) -> bool {
    false
}

/// Immediately terminates the current process with exit code `99` (skipping Rust `Drop` handlers,
/// faithfully simulating an abrupt OS crash) if `DOVETAIL_FAILPOINT == name`.
#[cfg(feature = "failpoints")]
#[inline]
pub fn check(name: &str) {
    if is_armed(name) {
        std::process::exit(99);
    }
}

#[cfg(not(feature = "failpoints"))]
#[inline(always)]
pub fn check(_name: &str) {}
