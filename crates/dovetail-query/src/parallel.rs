//! Reads a large table with several threads.
//!
//! This happens only below a step that keeps all rows or a summary of them, and only if everything on
//! the way needs nothing from the database. The parts of the table follow each other, and so do their
//! results, so that nobody can tell from the order of rows how many threads there were, unless there are
//! so many groups that they go to files.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel};
use std::sync::OnceLock;

use dovetail_common::{QueryCancelGuard, Result, Value};

use crate::eval::{eval_owned, Env, Scope};
use crate::join::{build, right_side};
use crate::plan::*;

/// Smaller tables are read before other threads have started.
const MIN_ROWS: u64 = 50_000;

/// Threads that help with a query at the moment, in the whole process.
static HELPERS: AtomicUsize = AtomicUsize::new(0);

struct Helpers(usize);

impl Helpers {
    /// As many as there are idle processors, as far as this can be known, but not more than `limit`. With more
    /// threads than processors a scan is not faster, but statements that only need a moment wait for their turn.
    fn get(env: &Env, limit: usize) -> Helpers {
        static PROCESSORS: OnceLock<usize> = OnceLock::new();
        let processors = PROCESSORS.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
        let most = processors.saturating_sub(env.db.running_statements().max(1));
        let mut count = 0;
        let _ = HELPERS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            count = most.saturating_sub(used).min(limit);
            Some(used + count)
        });
        Helpers(count)
    }
}

impl Drop for Helpers {
    fn drop(&mut self) {
        HELPERS.fetch_sub(self.0, Ordering::Relaxed);
    }
}

/// The table whose rows go through this plan one by one, and the joins on the way. `None` if there is
/// a step that needs all of them.
fn driving<'p>(plan: &'p Plan, joins: &mut Vec<(&'p Join, usize)>) -> Option<&'p Scan> {
    let mut plan = plan;
    loop {
        let (mut source, width) = match plan {
            Plan::Source { source, width } => (&**source, *width),
            Plan::Filter { input, .. } | Plan::Project { input, .. } | Plan::Truncate { input, .. } => {
                plan = input;
                continue;
            }
            _ => return None,
        };
        plan = loop {
            match source {
                Source::Scan(scan) => return scan.in_place.then_some(scan),
                Source::Filter { source: inner, .. } => source = inner,
                Source::Query { plan, lateral: false, .. } => break plan,
                Source::Join(join) if join.takes_apart() => source = &join.left,
                Source::Join(join) if !join.dependent && join.id.is_some() && matches!(join.kind, JoinKind::Inner | JoinKind::Left) => {
                    joins.push((join, width));
                    source = &join.left;
                }
                _ => return None,
            }
        };
    }
}

/// Runs `work` for every part of the table that `input` reads, if that is worth it. The results have
/// the order of the parts.
pub fn in_parts<T: Send>(input: &Plan, parent: Option<&Scope>, env: &Env, work: impl Fn(&Env) -> Result<T> + Sync) -> Result<Option<Vec<T>>> {
    let mut joins = vec![];
    let Some(scan) = driving(input, &mut joins) else { return Ok(None) };
    scan_in_parts(scan, joins, parent, env, work)
}

/// The same for a table whose rows go through these joins, each with the width of the rows.
pub(crate) fn scan_in_parts<T: Send>(
    scan: &Scan,
    joins: Vec<(&Join, usize)>,
    parent: Option<&Scope>,
    env: &Env,
    work: impl Fn(&Env) -> Result<T> + Sync,
) -> Result<Option<Vec<T>>> {
    if scan.table.rows < MIN_ROWS || !env.frozen.borrow().is_empty() {
        return Ok(None);
    }
    let helpers = Helpers::get(env, usize::MAX);
    if helpers.0 == 0 {
        return Ok(None);
    }
    let access = scan.access.map(&mut |e| eval_owned(e, &Scope::new(&[], parent), env))?;
    let mut parts = env.db.split(&scan.table, &access, helpers.0 + 1)?;
    if parts.len() < 2 {
        return Ok(None);
    }
    // The last rows of the table come first.
    if scan.order.as_ref().is_some_and(|order| order.descending) {
        parts.reverse();
    }
    // All threads use the same hash tables.
    for (join, width) in joins {
        // The rows of a query inside FROM stand one level further in, but a table that is kept uses no outer rows of it.
        // If it does not fit in memory, one thread goes on with what has been read.
        // The same if it has so few rows that an index finds their partners.
        let table = build(&right_side(join), width, parent, env)?;
        if !table.is_whole() || join.few.as_ref().is_some_and(|few| few.is_for(&table)) {
            return Ok(None);
        }
    }
    let (params, times, tables) = (env.params, env.times(), env.tables.borrow().clone());
    let canceled = QueryCancelGuard::current();
    // Together they may take as much as one thread.
    let memory = env.memory / parts.len();
    let first = parts.remove(0);
    let results = std::thread::scope(|scope| {
        let threads: Vec<_> = parts
            .into_iter()
            .map(|part| {
                let (work, tables, canceled, profile) = (&work, tables.clone(), canceled.clone(), env.profile.clone());
                let run = move || {
                    let _canceled = canceled.map(QueryCancelGuard::enter);
                    work(&Env::for_part(&*part, params, memory, times, tables, profile))
                };
                std::thread::Builder::new().name("dovetail-scan".into()).spawn_scoped(scope, run)
            })
            .collect();
        let mut results = vec![work(&Env::for_part(&*first, params, memory, times, tables.clone(), env.profile.clone()))];
        for thread in threads {
            results.push(match thread.map(|t| t.join()) {
                Ok(Ok(result)) => result,
                Ok(Err(panic)) => std::panic::resume_unwind(panic),
                Err(e) => Err(e.into()),
            });
        }
        results
    });
    results.into_iter().collect::<Result<Vec<T>>>().map(Some)
}

/// Calls `work` for all numbers below `count` in several threads, if there are idle processors. This
/// thread calls `take` with what they give, in any order. `input` must be a plan for which `in_parts`
/// has just had a result. The result is false if `take` wants no more.
pub fn in_threads<T: Send>(
    input: &Plan,
    parent: Option<&Scope>,
    env: &Env,
    count: usize,
    work: &(impl Fn(&Env, usize, &mut dyn FnMut(T) -> Result<bool>) -> Result<bool> + Sync),
    take: &mut dyn FnMut(T) -> Result<bool>,
) -> Result<bool> {
    let helpers = Helpers::get(env, usize::MAX);
    let mut parts = vec![];
    if let (Some(scan), true) = (driving(input, &mut vec![]), helpers.0 > 0) {
        // Nothing is read from the table, but every thread needs a view of the database.
        let access = scan.access.map(&mut |e| eval_owned(e, &Scope::new(&[], parent), env))?;
        parts = env.db.split(&scan.table, &access, helpers.0 + 1)?;
    }
    if parts.is_empty() {
        for number in 0..count {
            if !work(env, number, take)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let memory = env.memory / parts.len();
    let (params, times) = (env.params, env.times());
    let canceled = QueryCancelGuard::current();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let (sender, results) = sync_channel::<Result<T>>(1);
        for part in parts {
            let (sender, canceled, next, profile) = (sender.clone(), canceled.clone(), &next, env.profile.clone());
            let run = move || {
                let _canceled = canceled.map(QueryCancelGuard::enter);
                let env = Env::for_part(&*part, params, memory, times, Default::default(), profile);
                loop {
                    let number = next.fetch_add(1, Ordering::Relaxed);
                    if number >= count {
                        return;
                    }
                    // Nobody listens any more after an error or if there are enough rows.
                    match work(&env, number, &mut |result| Ok(sender.send(Ok(result)).is_ok())) {
                        Ok(true) => {}
                        Ok(false) => return,
                        Err(e) => return drop(sender.send(Err(e))),
                    }
                }
            };
            std::thread::Builder::new().name("dovetail-group".into()).spawn_scoped(scope, run)?;
        }
        drop(sender);
        for result in results {
            if !take(result?)? {
                return Ok(false);
            }
        }
        Ok(true)
    })
}

/// Another thread calls `make` until it returns false, and this one calls `take` with each result, in the same
/// order. `take` gives back what it got, to be filled again. So the rows of a statement that changes many of
/// them are read while the ones before are written. Returns false, and has done nothing, if `scan` is too
/// small for that or all processors are busy.
pub fn one_ahead<T: Send + Default>(
    scan: &Scan,
    env: &Env,
    make: &mut (impl FnMut(&Env, &mut T) -> Result<bool> + Send),
    take: &mut dyn FnMut(&mut T) -> Result<()>,
) -> Result<bool> {
    if scan.table.rows < MIN_ROWS || !env.frozen.borrow().is_empty() {
        return Ok(false);
    }
    let helpers = Helpers::get(env, 1);
    if helpers.0 == 0 {
        return Ok(false);
    }
    // As in `in_threads`, only for the view of the database.
    let access = scan.access.map(&mut |e| eval_owned(e, &Scope::new(&[], None), env))?;
    let Some(part) = env.db.split(&scan.table, &access, 2)?.pop() else { return Ok(false) };
    let (params, memory, times, profile) = (env.params, env.memory, env.times(), env.profile.clone());
    let canceled = QueryCancelGuard::current();
    std::thread::scope(|scope| {
        let (sender, results) = sync_channel::<Result<T>>(1);
        let (give_back, used) = channel::<T>();
        let run = move || {
            let _canceled = canceled.map(QueryCancelGuard::enter);
            let env = Env::for_part(&*part, params, memory, times, Default::default(), profile);
            loop {
                let mut result = used.try_recv().unwrap_or_default();
                let result = match make(&env, &mut result) {
                    Ok(true) => Ok(result),
                    Ok(false) => return,
                    Err(e) => Err(e),
                };
                // Nobody listens any more after an error.
                let is_last = result.is_err();
                if sender.send(result).is_err() || is_last {
                    return;
                }
            }
        };
        let Ok(thread) = std::thread::Builder::new().name("dovetail-ahead".into()).spawn_scoped(scope, run) else { return Ok(false) };
        for result in results {
            let mut result = result?;
            take(&mut result)?;
            let _ = give_back.send(result);
        }
        thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        Ok(true)
    })
}

/// The values that a plan may take to other threads.
#[allow(dead_code)]
fn check_threads(plan: &Plan, value: &Value, scope: &Scope) {
    fn shared<T: Sync>(_: &T) {}
    shared(plan);
    shared(value);
    shared(scope);
}
