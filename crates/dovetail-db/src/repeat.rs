//! The short way for a statement that runs again and again in a transaction.
//!
//! What a statement looks up before it changes a row is the same the next time, as long as neither the
//! schema nor a setting has changed. Only simple changes of one table are done here. Whatever is unusual,
//! an error included, leaves no trace, and the statement runs the long way, which knows what to do.

use std::sync::{Arc, Mutex};

use dovetail_common::{Result, TxnId, Value};
use dovetail_query::analyze::write::{Change, Delete, Insert, Main, Update};
use dovetail_query::eval::{eval_owned, Env, Scope};
use dovetail_query::plan::{Expr, Plan, Row, Table};
use dovetail_storage::encode_i64_key;
use dovetail_txn::lock_manager::take_blocker;

use crate::catalog::{Catalog, TableEntry};
use crate::connection::{Args, Ready};
use crate::read::set;
use crate::rules::{storage_of, Nothing, Rules};
use crate::session::Session;
use crate::tx::{Put, Tx};
use crate::write::{rewrite, Room};
use crate::Database;

/// How many statements a transaction keeps.
const MOST: usize = 4;

type Plans = Arc<Mutex<Option<Arc<Ready>>>>;

/// The last statements of a transaction that change something.
#[derive(Default)]
pub(crate) struct Repeats {
    all: Vec<Repeat>,
    /// The next one to be replaced.
    next: usize,
}

struct Repeat {
    /// Where the statement keeps its plan, which tells it from others.
    of: Plans,
    transaction: TxnId,
    settings: u64,
    /// `None` after the first time, and if the statement is not simple.
    known: Option<Known>,
    is_tried: bool,
}

struct Known {
    ready: Arc<Ready>,
    catalog: Arc<Catalog>,
    entry: Arc<TableEntry>,
    rules: Arc<Rules>,
    nothing: Nothing,
    row: Row,
    /// For a row that is found by its key.
    room: Option<Room>,
}

enum Simple<'p> {
    Insert(&'p [Vec<Expr>]),
    Update(&'p Update),
    Delete(&'p Delete),
}

fn simple(ready: &Ready) -> Option<(Simple<'_>, &Arc<Table>)> {
    let work = &ready.work;
    if !work.first.is_empty() || !work.last.is_empty() || !ready.locked.is_empty() {
        return None;
    }
    let Main::Change(change) = &work.main else { return None };
    Some(match change {
        change if !change.checks().is_empty() => return None,
        Change::Insert(Insert { table, plan: Plan::Values(rows), or_replace: false, on_conflict: None, returning: None, .. }) => {
            (Simple::Insert(rows), table)
        }
        Change::Update(update @ Update { returning: None, .. }) => (Simple::Update(update), &update.table),
        Change::Delete(delete @ Delete { returning: None, .. }) => (Simple::Delete(delete), &delete.table),
        _ => return None,
    })
}

impl Known {
    fn new(db: &Database, session: &Session, tx: &Tx, ready: Arc<Ready>) -> Option<Known> {
        let catalog = tx.begun_with.clone();
        if tx.catalog.is_some() || session.flags().is_serializable || !db.is_catalog(&catalog) {
            return None;
        }
        let (change, table) = simple(&ready)?;
        let entry = catalog.by_id.get(&storage_of(table))?.clone();
        let rules = entry.rules.get()?.clone();
        let is_alone = catalog.triggers.keys().all(|(table, _)| *table != entry.id) && entry.foreign_keys().next().is_none();
        let mut room = None;
        let is_simple = match change {
            Simple::Insert(rows) => rows.iter().flatten().all(Expr::is_immutable),
            Simple::Update(Update { plan, .. }) | Simple::Delete(Delete { plan, .. }) => {
                let plan = plan.by_key()?;
                room = Some(Room::new(&plan));
                entry.indexes.is_empty()
                    && catalog.references_to(entry.id).is_empty()
                    && std::iter::once(plan.key).chain(plan.filter).chain(plan.exprs).all(Expr::is_immutable)
            }
        };
        if !is_alone || !is_simple || !rules.are_immutable {
            return None;
        }
        let nothing = Nothing::new(&db.json_dict, &catalog.types);
        Some(Known { catalog, entry, rules, nothing, row: vec![], room, ready })
    }

    /// Returns the number of rows, or nothing if the long way is needed.
    fn run(&mut self, db: &Database, tx: &mut Tx, params: &[Value]) -> Result<Option<u64>> {
        let Known { ready, entry, rules, nothing, row, room, .. } = self;
        let Some((change, _)) = simple(ready) else { return Ok(None) };
        // These statements look for nothing in an index.
        tx.flush_many_deltas(db)?;
        let env = Env::without_clock(&*nothing, params);
        let rows = match change {
            Simple::Update(update) => {
                let (Some(plan), Some(room)) = (update.plan.by_key(), room) else { return Ok(None) };
                return rewrite(db, tx, entry, &plan, Some((&update.columns, rules)), &env, room);
            }
            Simple::Delete(delete) => {
                let (Some(plan), Some(room)) = (delete.plan.by_key(), room) else { return Ok(None) };
                tx.prepare_deletes(db);
                return rewrite(db, tx, entry, &plan, None, &env, room);
            }
            Simple::Insert(rows) => rows,
        };
        for exprs in rows {
            // The memory of the last row's texts is used again.
            row.resize(exprs.len(), Value::Null);
            for (slot, e) in row.iter_mut().zip(exprs) {
                match e {
                    Expr::Const(value) => set(slot, value.as_ref()),
                    Expr::Param(i) if *i < params.len() => set(slot, params[*i].as_ref()),
                    e => *slot = eval_owned(e, &Scope::new(&[], None), &env)?,
                }
            }
            rules.generate(row, &env)?;
            rules.check(entry, row, &env)?;
            let number = match entry.key.map(|column| &row[column]) {
                Some(Value::Int64(n)) => *n,
                Some(_) => return Ok(None),
                None => entry.state.next_key.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            };
            if !matches!(tx.put(db, entry, encode_i64_key(number), row, false)?, Put::Done(same) if same.is_empty()) {
                return Ok(None);
            }
        }
        Ok(Some(rows.len() as u64))
    }
}

impl Repeats {
    /// Runs the statement if it is known, which is so from the third time on. The snapshot of the
    /// transaction must be that for the statement.
    pub fn run(&mut self, db: &Database, session: &Session, tx: &mut Tx, of: &Plans, args: Args) -> Result<Option<u64>> {
        let Some(repeat) = self.all.iter_mut().find(|r| Arc::ptr_eq(&r.of, of)) else { return Ok(None) };
        let Some(known) = &mut repeat.known else { return Ok(None) };
        let is_same = repeat.transaction == tx.id()
            && repeat.settings == session.settings_version.get()
            && tx.catalog.is_none()
            && Arc::ptr_eq(&known.catalog, &tx.begun_with)
            && db.is_catalog(&known.catalog);
        if !is_same {
            repeat.known = None;
            repeat.is_tried = false;
            return Ok(None);
        }
        let ready = known.ready.clone();
        let Some(params) = args.bind_alone(&ready, &known.nothing) else { return Ok(None) };
        let mark = tx.mark();
        let result = known.run(db, tx, &params);
        if let Ok(Some(count)) = result {
            return Ok(Some(count));
        }
        tx.undo_to(db, mark);
        let _ = take_blocker();
        match result {
            // It has waited long enough, and must not do so again.
            Err(e) if matches!(e.sqlstate(), "55P03" | "40P01" | "57014") => Err(e),
            _ => Ok(None),
        }
    }

    /// The statement has run the long way.
    pub fn note(&mut self, db: &Database, session: &Session, tx: &Tx, of: &Plans, ready: &Arc<Ready>) {
        let (transaction, settings) = (tx.id(), session.settings_version.get());
        let new = || Repeat { of: of.clone(), transaction, settings, known: None, is_tried: false };
        let Some(repeat) = self.all.iter_mut().find(|r| Arc::ptr_eq(&r.of, of)) else {
            if self.all.len() < MOST {
                self.all.push(new());
            } else {
                self.all[self.next] = new();
                self.next = (self.next + 1) % MOST;
            }
            return;
        };
        if (repeat.transaction, repeat.settings) != (transaction, settings) {
            *repeat = new();
        } else if !std::mem::replace(&mut repeat.is_tried, true) {
            repeat.known = Known::new(db, session, tx, ready.clone());
        }
    }

    pub fn clear(&mut self) {
        self.all.clear();
    }
}
