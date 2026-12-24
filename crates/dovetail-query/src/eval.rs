//! What a running statement knows, and the evaluation of expressions.

use std::cell::Cell;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use dovetail_common::datetime::now_micros;
use dovetail_common::{check_query_canceled, Result, SqlType, Value};
use dovetail_json::JsonKeyDict;

use crate::cast::Names;

/// What queries need from the database.
pub trait Database: Names {
    /// Calls a function that depends on the database or the session, such as `nextval`.
    fn system(&self, name: &str, args: &[Value]) -> Result<Value>;
    /// When the transaction started.
    fn transaction_time(&self) -> i64;
}

thread_local! {
    /// The state of `random()`, which `setseed` sets for the session.
    static SEED: Cell<u64> = Cell::new(RandomState::new().build_hasher().finish());
}

/// The state of one running statement.
pub struct Env<'a> {
    pub db: &'a dyn Database,
    pub params: &'a [Value],
    now: i64,
    started: i64,
}

impl Names for Env<'_> {
    fn dict(&self) -> &JsonKeyDict {
        self.db.dict()
    }

    fn name_of(&self, ty: &SqlType, oid: i64) -> String {
        self.db.name_of(ty, oid)
    }

    fn oid_of(&self, ty: &SqlType, name: &str) -> Result<i64> {
        self.db.oid_of(ty, name)
    }
}

impl<'a> Env<'a> {
    pub fn new(db: &'a dyn Database, params: &'a [Value]) -> Env<'a> {
        Env { db, params, now: db.transaction_time(), started: now_micros() }
    }

    /// The time of the transaction, which does not change until its end.
    pub fn now(&self) -> i64 {
        self.now
    }

    pub fn statement_time(&self) -> i64 {
        self.started
    }

    pub fn system(&self, name: &str, args: &[Value]) -> Result<Value> {
        self.db.system(name, args)
    }

    pub fn set_seed(&self, seed: u64) {
        SEED.set(seed);
    }

    /// The next number of the sequence that `setseed` starts (SplitMix64).
    pub fn random_bits(&self) -> u64 {
        let state = SEED.get().wrapping_add(0x9e37_79b9_7f4a_7c15);
        SEED.set(state);
        let mixed = (state ^ state >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ mixed >> 31
    }

    /// Bits that nobody can guess: a hash with keys from the operating system.
    pub fn secure_random_bits(&self) -> u64 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_i64(self.unique_micros());
        hasher.finish()
    }

    /// The time, but never the same twice.
    pub fn unique_micros(&self) -> i64 {
        static LAST: AtomicI64 = AtomicI64::new(0);
        let now = now_micros();
        let last = LAST.try_update(Relaxed, Relaxed, |last| Some(now.max(last + 1))).unwrap_or(now);
        now.max(last + 1)
    }

    pub fn sleep(&self, seconds: f64) -> Result<()> {
        let start = Instant::now();
        let length = Duration::try_from_secs_f64(seconds.max(0.0)).unwrap_or(Duration::MAX);
        while let Some(rest) = length.checked_sub(start.elapsed()).filter(|r| !r.is_zero()) {
            check_query_canceled()?;
            std::thread::sleep(rest.min(Duration::from_millis(10)));
        }
        Ok(())
    }
}
