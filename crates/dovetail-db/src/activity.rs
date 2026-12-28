//! What the clients of a server are doing, for `pg_stat_activity` and `pg_cancel_backend`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use dovetail_common::datetime::now_micros;

/// PostgreSQL also keeps so many bytes of a statement.
const MAX_TEXT: usize = 1023;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Default)]
pub(crate) struct Doing {
    pub state: &'static str,
    /// The current statement, or the last one.
    pub query: String,
    pub query_start: Option<i64>,
    pub state_change: i64,
}

/// One client of the server.
pub struct Activity {
    pub(crate) user: String,
    pub(crate) database: String,
    pub(crate) application: String,
    pub(crate) start: i64,
    cancel: Arc<AtomicBool>,
    doing: Mutex<Doing>,
}

impl Activity {
    pub fn begin(&self, sql: &str) {
        let end = (0..=sql.len().min(MAX_TEXT)).rev().find(|&i| sql.is_char_boundary(i)).unwrap_or(0);
        let now = now_micros();
        let mut doing = lock(&self.doing);
        doing.state = "active";
        doing.query.clear();
        doing.query.push_str(&sql[..end]);
        (doing.query_start, doing.state_change) = (Some(now), now);
    }

    /// The client has its turn.
    pub fn wait(&self, state: &'static str) {
        let mut doing = lock(&self.doing);
        (doing.state, doing.state_change) = (state, now_micros());
    }

    pub(crate) fn doing(&self) -> Doing {
        lock(&self.doing).clone()
    }
}

#[derive(Default)]
pub(crate) struct Activities(Mutex<BTreeMap<u32, Arc<Activity>>>);

impl Activities {
    pub fn add(&self, session: u32, [user, database, application]: [String; 3], cancel: Arc<AtomicBool>) -> Arc<Activity> {
        let start = now_micros();
        let doing = Mutex::new(Doing { state: "idle", state_change: start, ..Doing::default() });
        let own = Arc::new(Activity { user, database, application, start, cancel, doing });
        lock(&self.0).insert(session, own.clone());
        own
    }

    pub fn remove(&self, session: u32) {
        lock(&self.0).remove(&session);
    }

    pub fn all(&self) -> Vec<(u32, Arc<Activity>)> {
        lock(&self.0).iter().map(|(id, own)| (*id, own.clone())).collect()
    }

    pub fn has(&self, session: i64) -> bool {
        u32::try_from(session).is_ok_and(|id| lock(&self.0).contains_key(&id))
    }

    /// Makes the statement of a client end with an error. False if there is no such client.
    pub fn cancel(&self, session: i64) -> bool {
        let found = u32::try_from(session).ok().and_then(|id| lock(&self.0).get(&id).cloned());
        found.is_some_and(|own| {
            own.cancel.store(true, Ordering::Relaxed);
            true
        })
    }
}
