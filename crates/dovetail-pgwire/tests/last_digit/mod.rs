//! Some functions take their last digit from the mathematical library of the system. The expected results
//! come from PostgreSQL on Ubuntu 24.04, where every digit has to be the same.

/// Whether another library explains the difference: the case is one of `cases.txt`, and the results are the
/// same number up to the last digits.
pub fn differs_in_last_digit(case: &str, got: &str, want: &str) -> bool {
    let number = |s: &str| s.strip_prefix('(')?.strip_suffix(')')?.parse::<f64>().ok().filter(|n| n.is_finite());
    let (Some(got), Some(want)) = (number(got), number(want)) else { return false };
    !cfg!(target_os = "linux") && (got - want).abs() <= want.abs() * 1e-14 && include_str!("cases.txt").lines().any(|l| l == case)
}
