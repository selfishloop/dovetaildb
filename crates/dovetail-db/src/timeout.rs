//! `statement_timeout`: one thread watches the statements of all connections that have a limit.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use dovetail_common::{DovetailError, QueryCancelGuard, Result};

/// How long the thread stays when there is nothing to watch.
const IDLE: Duration = Duration::from_secs(10);

struct Watched {
    /// Makes the statement stop.
    canceled: Arc<AtomicBool>,
    is_late: Arc<AtomicBool>,
}

struct Watch {
    statements: BTreeMap<(Instant, u64), Watched>,
    is_running: bool,
}

static WATCH: Mutex<Watch> = Mutex::new(Watch { statements: BTreeMap::new(), is_running: false });
static CHANGED: Condvar = Condvar::new();

fn watch() {
    let mut watch = WATCH.lock().unwrap();
    loop {
        let now = Instant::now();
        while let Some(first) = watch.statements.first_entry().filter(|e| e.key().0 <= now) {
            let late = first.remove();
            late.is_late.store(true, Ordering::Relaxed);
            late.canceled.store(true, Ordering::Relaxed);
        }
        let wait = watch.statements.first_key_value().map(|((end, _), _)| *end - now);
        let (guard, result) = CHANGED.wait_timeout(watch, wait.unwrap_or(IDLE)).unwrap();
        watch = guard;
        if wait.is_none() && result.timed_out() && watch.statements.is_empty() {
            watch.is_running = false;
            return;
        }
    }
}

struct Timer {
    key: (Instant, u64),
    is_late: Arc<AtomicBool>,
}

impl Timer {
    fn start(limit: Duration, canceled: Arc<AtomicBool>) -> Result<Timer> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let timer = Timer { key: (Instant::now() + limit, NEXT.fetch_add(1, Ordering::Relaxed)), is_late: Arc::default() };
        let mut watch = WATCH.lock().unwrap();
        if !watch.is_running {
            std::thread::Builder::new().name("dovetail-timeout".into()).stack_size(128 << 10).spawn(self::watch)?;
            watch.is_running = true;
        }
        watch.statements.insert(timer.key, Watched { canceled, is_late: timer.is_late.clone() });
        if watch.statements.first_key_value().is_some_and(|(key, _)| *key == timer.key) {
            CHANGED.notify_one();
        }
        Ok(timer)
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        WATCH.lock().unwrap().statements.remove(&self.key);
    }
}

pub(crate) fn late() -> DovetailError {
    DovetailError::sql("57014", "canceling statement due to statement timeout")
}

/// Runs a statement that is canceled when it takes longer than `limit`.
pub(crate) fn run<R>(limit: Duration, f: impl FnOnce() -> Result<R>) -> Result<R> {
    let flag = QueryCancelGuard::current().unwrap_or_default();
    let _guard = QueryCancelGuard::enter(flag.clone());
    let timer = Timer::start(limit, flag.clone())?;
    let result = f();
    let is_late = timer.is_late.clone();
    drop(timer);
    if !is_late.load(Ordering::Relaxed) {
        return result;
    }
    flag.store(false, Ordering::Relaxed);
    result.map_err(|e| match e {
        DovetailError::QueryCanceled => late(),
        e => e,
    })
}
