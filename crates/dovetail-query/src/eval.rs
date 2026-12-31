//! What a running statement knows, and the evaluation of expressions.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use dovetail_common::hash::{FastState, IdMap};
use dovetail_common::stack;
use dovetail_common::datetime::now_micros;
use dovetail_common::timezone::Zone;
use dovetail_common::{check_query_canceled, DovetailError, Result, SqlType, Value};
use dovetail_json::JsonKeyDict;

use crate::analyze::write::TargetTable;
use crate::array::Array;
use crate::cast::{cast, value_text, Names};
use crate::by_index::{IndexGroup, IndexStep, NullRows};
use crate::checks::{Check, Partners};
use crate::exec;
use crate::join::HashTable;
use crate::func::{array as arrays, Args, Kind};
use crate::plan::{Access, Call, Expr, LockedTable, Order, Relation, Row, Subquery, SubqueryKind, Table};
use crate::profile::Profile;
use crate::text::push_record_field;
use crate::totals::{Totals, TotalsRequest};
use crate::value::{compare, compare_nullable, push_key, KeyTable};

/// The rows and columns of a table that a query wants.
pub struct ScanRequest<'a> {
    pub table: &'a Table,
    pub access: &'a Access<Value>,
    pub order: Option<Order>,
    /// The columns to read, first those that the filter needs.
    pub columns: &'a [usize],
    pub filter_columns: usize,
    /// The slot of column 0.
    pub offset: usize,
    /// The slot for the key of the row in storage.
    pub key_slot: Option<usize>,
    /// If there is a filter, else it need not be called.
    pub has_filter: bool,
    /// If the filter may run while pages are locked.
    pub filter_is_pure: bool,
    /// If rows may be given out while pages are locked.
    pub in_place: bool,
    /// The first conditions of the filter. The database may leave out rows for which they do not hold,
    /// and count them in `removed`.
    pub checks: &'a [Check],
    pub removed: &'a Cell<u64>,
    /// How many rows are wanted, if that is known.
    pub wanted: Option<usize>,
    /// To be set before the filter is called: if `access` alone tells that the row matches its condition,
    /// or all `checks` hold. The filter then only looks at the other conditions.
    pub is_sure: &'a Cell<bool>,
    pub by_keys: Option<ByKeysRequest<'a>>,
}

/// What a query needs if the rows come from the keys of an index alone.
pub struct ByKeysRequest<'a> {
    pub columns: &'a [usize],
    pub has_filter: bool,
    /// To be set before the filter is called.
    pub is_used: &'a Cell<bool>,
}

/// Gets a row and returns false if it wants no more.
pub type Emit<'a> = &'a mut dyn FnMut(&mut Row) -> Result<bool>;

/// What queries need from the database.
pub trait Database: Names {
    /// The table or view that a name in a query stands for.
    fn relation(&self, name: &str) -> Result<Option<Relation>>;
    /// Writes the rows into the slots of `row` and calls `emit` for those that `filter` accepts.
    fn scan(&self, request: &ScanRequest, row: &mut Row, filter: &mut dyn FnMut(&Row) -> Result<bool>, emit: Emit) -> Result<()>;
    /// How many statements run at the moment, this one included. Each may need a processor.
    fn running_statements(&self) -> usize {
        1
    }
    /// Up to `count` parts of a table that together give the rows of `access`, one after the other.
    /// Each knows nothing but its rows, so that other threads can read them. Empty if there is too little to read.
    fn split<'s>(&'s self, _table: &Table, _access: &Access<Value>, _count: usize) -> Result<Vec<Box<dyn Database + Send + 's>>> {
        Ok(vec![])
    }
    /// The next group of about `count` rows of an index, but not more than `most`.
    fn next_in_index(&self, _table: &Table, _group: &IndexGroup, _count: usize, _most: usize) -> Result<IndexStep> {
        Ok(IndexStep::TooMany)
    }
    /// About `count` entries of an index whose first columns are `equal` to values and whose next one is NULL,
    /// from the last one down or from [`NullRows::next`]. `None` if the index does not have them.
    fn nulls_in_index(&self, _table: &Table, _index: usize, _equal: &[Value], _end: Option<&[u8]>, _count: usize) -> Result<Option<NullRows>> {
        Ok(None)
    }
    /// Adds the values of all rows that fit to `totals` and returns how many rows that are. Nothing is
    /// done if the database cannot do this, or only by building rows.
    fn add_up(&self, _request: &TotalsRequest, _totals: &mut [Totals]) -> Result<Option<i64>> {
        Ok(None)
    }
    /// Calls `give` with the different values that the first `count` columns of an index have together and how
    /// many rows have them. Returns false, and has done nothing, if the index cannot tell, or not faster than
    /// the table.
    fn groups_in_index(&self, _table: &Table, _index: usize, _count: usize, _give: &mut dyn FnMut(&[Value], i64) -> Result<()>) -> Result<bool> {
        Ok(false)
    }
    /// Calls a function that depends on the database or the session, such as `nextval`.
    fn system(&self, name: &str, args: &[Value]) -> Result<Value>;
    /// The type of a name that only the catalog knows, which may be that of an array.
    fn type_named(&self, name: &str) -> Result<SqlType> {
        Err(DovetailError::sql("42704", format!("type \"{name}\" does not exist")))
    }
    /// A type as a query has it, with what the catalog knows.
    fn known_type(&self, ty: &SqlType) -> Result<SqlType> {
        Ok(match ty {
            SqlType::Named(name) => self.type_named(name)?,
            SqlType::Array(item) => match self.known_type(item)? {
                array @ SqlType::Array(_) => array,
                item => SqlType::Array(Box::new(item)),
            },
            ty => ty.clone(),
        })
    }
    /// How many bytes one step of a statement may keep in memory. More goes to a file.
    fn work_memory(&self) -> usize {
        16 << 20
    }
    /// Where to note what the steps of plans do, if somebody wants to know.
    fn profile(&self) -> Option<Arc<Profile>> {
        None
    }
    /// When the transaction started.
    fn transaction_time(&self) -> i64;
    /// A table that a statement in a WITH clause changes.
    fn target(&self, name: &str) -> Result<TargetTable> {
        Err(DovetailError::unsupported(format!("changing \"{name}\" here")))
    }
    /// Locks the row with this key. The result is false if it must be skipped.
    fn lock_row(&self, locked: &LockedTable, _key: i64) -> Result<bool> {
        Err(DovetailError::unsupported(format!("{} here", locked.lock.sql())))
    }
}

thread_local! {
    /// The state of `random()`, which `setseed` sets for the session.
    static SEED: Cell<u64> = Cell::new(RandomState::new().build_hasher().finish());
}

/// The state of one running statement.
pub struct Env<'a> {
    pub db: &'a dyn Database,
    pub params: &'a [Value],
    /// See [`Database::work_memory`].
    pub(crate) memory: usize,
    pub profile: Option<Arc<Profile>>,
    now: i64,
    /// When the statement has begun, if anybody has asked.
    started: OnceCell<i64>,
    subqueries: RefCell<IdMap<usize, Memo>>,
    sets: RefCell<IdMap<usize, Rc<ValueSet>>>,
    /// Rows of CTEs, recursions and joins.
    pub(crate) rows: RefCell<IdMap<usize, Rc<Vec<Row>>>>,
    pub(crate) tables: RefCell<IdMap<usize, Arc<HashTable>>>,
    /// For a table that is read next, by [`crate::profile::key`]: the join that its rows go to.
    pub(crate) partners: RefCell<IdMap<usize, Partners>>,
    /// How often an index was used in place of the hash table with this number.
    lookups: RefCell<IdMap<usize, u64>>,
    /// For the join or scan that begins next: how many of its rows are perhaps enough.
    pub(crate) wanted: Cell<Option<usize>>,
    /// Rows of tables, with their keys, as they were before the statement changed them; by OID.
    pub(crate) frozen: RefCell<IdMap<i64, Rc<Vec<Row>>>>,
}

/// Results of a subquery by the values of the columns around it.
#[derive(Default)]
struct Memo {
    answers: HashMap<Vec<u8>, Rc<Answer>, FastState>,
    lookups: usize,
    hits: usize,
}

enum Answer {
    One(Value),
    Set(ValueSet),
    Rows(Vec<Row>),
}

/// The right side of an IN.
#[derive(Default)]
struct ValueSet {
    keys: KeyTable,
    has_null: bool,
    /// All rows if they have several columns, for comparisons with NULL.
    rows: Vec<Row>,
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

    fn zone(&self) -> &Zone {
        self.db.zone()
    }

    fn now(&self) -> i64 {
        self.now
    }
}

impl<'a> Env<'a> {
    pub fn new(db: &'a dyn Database, params: &'a [Value]) -> Env<'a> {
        let env = Env::without_clock(db, params);
        env.start_clock();
        env
    }

    /// The time of the statement is that of the first call of [`Env::start_clock`]. Looking at the clock
    /// takes a noticeable part of a statement that changes one row.
    pub fn without_clock(db: &'a dyn Database, params: &'a [Value]) -> Env<'a> {
        Env {
            db,
            params,
            memory: db.work_memory(),
            profile: db.profile(),
            now: db.transaction_time(),
            started: OnceCell::new(),
            subqueries: RefCell::default(),
            sets: RefCell::default(),
            rows: RefCell::default(),
            tables: RefCell::default(),
            partners: RefCell::default(),
            lookups: RefCell::default(),
            wanted: Cell::new(None),
            frozen: RefCell::default(),
        }
    }

    pub fn start_clock(&self) -> i64 {
        *self.started.get_or_init(now_micros)
    }

    /// The same statement in another thread, where all it reads from the database is a part of a table.
    pub(crate) fn for_part<'p>(
        db: &'p dyn Database,
        params: &'p [Value],
        memory: usize,
        times: (i64, i64),
        tables: IdMap<usize, Arc<HashTable>>,
        profile: Option<Arc<Profile>>,
    ) -> Env<'p> {
        Env { memory, profile, now: times.0, started: times.1.into(), tables: RefCell::new(tables), ..Env::without_clock(db, params) }
    }

    pub(crate) fn times(&self) -> (i64, i64) {
        (self.now, self.start_clock())
    }

    /// From now on queries see the table as it is now, whatever happens to it.
    pub fn freeze(&self, table: &Table) -> Result<()> {
        if self.frozen.borrow().contains_key(&table.oid) {
            return Ok(());
        }
        let count = table.columns.len();
        let columns: Vec<usize> = (0..count).collect();
        let request = ScanRequest {
            table,
            access: &Access::All,
            order: None,
            columns: &columns,
            filter_columns: 0,
            offset: 0,
            key_slot: Some(count),
            has_filter: true,
            filter_is_pure: true,
            in_place: false,
            checks: &[],
            removed: &Cell::new(0),
            is_sure: &Cell::new(false),
            by_keys: None,
            wanted: None,
        };
        let (mut rows, mut row) = (vec![], vec![Value::Null; count + 1]);
        self.db.scan(&request, &mut row, &mut |_| Ok(true), &mut |row| {
            rows.push(row.clone());
            Ok(true)
        })?;
        self.frozen.borrow_mut().insert(table.oid, Rc::new(rows));
        Ok(())
    }

    /// Gives the result of a statement in a WITH clause to those that read it.
    pub fn keep(&self, id: usize, rows: Vec<Row>) {
        self.rows.borrow_mut().insert(id, Rc::new(rows));
    }

    /// The time of the transaction, which does not change until its end.
    pub fn now(&self) -> i64 {
        self.now
    }

    pub fn statement_time(&self) -> i64 {
        self.start_clock()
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

/// The current row and those of the queries around.
#[derive(Clone, Copy)]
pub struct Scope<'a> {
    pub row: &'a [Value],
    pub parent: Option<&'a Scope<'a>>,
}

impl<'a> Scope<'a> {
    pub const EMPTY: Scope<'static> = Scope { row: &[], parent: None };

    pub fn new(row: &'a [Value], parent: Option<&'a Scope<'a>>) -> Scope<'a> {
        Scope { row, parent }
    }

    fn outer(&self, level: usize) -> &'a [Value] {
        let (mut row, mut next) = (self.row, self.parent);
        for _ in 0..level {
            let Some(scope) = next else { return &[] };
            (row, next) = (scope.row, scope.parent);
        }
        row
    }
}

fn internal(what: &str) -> DovetailError {
    DovetailError::sql("XX000", format!("internal error: {what}"))
}

impl ValueSet {
    fn add(&mut self, row: &[Value]) {
        if row.contains(&Value::Null) {
            self.has_null = true;
        } else {
            self.keys.insert(&row_key(row));
        }
        if row.len() > 1 {
            self.rows.push(row.to_vec());
        }
    }

    /// `row IN (..)`
    fn contains(&self, row: &[Cow<Value>]) -> Option<bool> {
        if self.keys.is_empty() && !self.has_null {
            return Some(false);
        }
        let known = row.iter().all(|v| **v != Value::Null);
        if known {
            let mut key = vec![];
            row.iter().for_each(|v| push_key(v, &mut key));
            if self.keys.get(&key).is_some() {
                return Some(true);
            }
            if !self.has_null {
                return Some(false);
            }
        }
        // Unknown if a row could be equal, with other values in place of NULL.
        let possible = |other: &Row| row.iter().zip(other).all(|(a, b)| **a == Value::Null || *b == Value::Null || compare(a, b).is_eq());
        (row.len() > 1 && !self.rows.iter().any(possible)).then_some(false)
    }
}

/// Bytes that are the same for equal rows.
pub(crate) fn row_key(row: &[Value]) -> Vec<u8> {
    let mut key = Vec::with_capacity(row.len() * 9);
    row.iter().for_each(|v| push_key(v, &mut key));
    key
}

fn to_truth(value: &Value) -> Result<Option<bool>> {
    match value {
        Value::Bool(b) => Ok(Some(*b)),
        Value::Null => Ok(None),
        other => Err(internal(&format!("{other:?} is not a truth value"))),
    }
}

fn from_truth(b: Option<bool>) -> Cow<'static, Value> {
    Cow::Owned(b.map_or(Value::Null, Value::Bool))
}

/// The result of `ANY` or `ALL` for the results of the single comparisons.
fn quantify(results: impl Iterator<Item = Result<Option<bool>>>, all: bool) -> Result<Option<bool>> {
    let mut unknown = false;
    for result in results {
        match result? {
            Some(b) if b != all => return Ok(Some(b)),
            Some(_) => {}
            None => unknown = true,
        }
    }
    Ok(if unknown { None } else { Some(all) })
}

impl Call {
    fn call<'v>(&'v self, values: &[Cow<'v, Value>], env: &'v Env<'v>) -> Result<Cow<'v, Value>> {
        let Kind::Scalar { call, strict } = &self.function.0.kind else {
            return Err(internal(&format!("{} is not a plain function", self.function.0.name)));
        };
        if *strict && values.iter().any(|v| matches!(**v, Value::Null)) {
            return Ok(Cow::Owned(Value::Null));
        }
        call(&Args { values, types: &self.types, ret: &self.ret, columns: &[], env }).and_then(sized).map(Cow::Owned)
    }
}

/// Refuses values that are too large. Some functions double a text, and with enough of them inside each
/// other there is no memory for the result.
#[inline]
fn sized(value: Value) -> Result<Value> {
    match &value {
        Value::Text(s) => crate::func::check_size(s.len())?,
        Value::Blob(bytes) | Value::Jsonb(bytes) | Value::Array(bytes) => crate::func::check_size(bytes.len())?,
        _ => {}
    }
    Ok(value)
}

impl crate::plan::JsonSearch {
    fn eval<'v>(&'v self, scope: &Scope<'v>, env: &'v Env<'v>) -> Result<Cow<'v, Value>> {
        let [document, path, variables] = &self.args;
        let (document, path) = (document.eval(scope, env)?, path.eval(scope, env)?);
        let (Value::Jsonb(document), Value::Text(path)) = (&*document, &*path) else { return Ok(Cow::Owned(Value::Null)) };
        let variables = variables.eval(scope, env)?;
        let variables = if let Value::Jsonb(all) = &*variables { Some(&all[..]) } else { None };
        // An error in the path itself is always one.
        let path = crate::func::jsonpath::cached(path)?;
        let instead = match crate::func::json::search(self.kind, document, &path, variables, &self.ty, env) {
            Ok(Some(value)) => return Ok(Cow::Owned(value)),
            Ok(None) => match &self.on_empty {
                Some(instead) => instead,
                None => return Err(DovetailError::sql("22035", "no SQL/JSON item found for specified path")),
            },
            Err(e) => match &self.on_error {
                Some(instead) if crate::func::jsonpath::can_be_silenced(&e) => instead,
                _ => return Err(e),
            },
        };
        instead.eval(scope, env)
    }
}

impl Expr {
    #[inline]
    pub fn eval<'v>(&'v self, scope: &Scope<'v>, env: &'v Env<'v>) -> Result<Cow<'v, Value>> {
        match self {
            Expr::Const(value) => Ok(Cow::Borrowed(value)),
            Expr::Column(i) if *i < scope.row.len() => Ok(Cow::Borrowed(&scope.row[*i])),
            Expr::Param(i) if *i < env.params.len() => Ok(Cow::Borrowed(&env.params[*i])),
            _ => self.eval_more(scope, env),
        }
    }

    /// If this is one number times another.
    #[inline]
    fn is_product(&self) -> bool {
        matches!(self, Expr::Call(call) if call.args.len() == 2 && call.function.0.name == "*")
    }

    /// The value if it is an integer that is quick to get. Otherwise [`Expr::eval`] tells what it is.
    #[inline]
    fn quick_int(&self, scope: &Scope, env: &Env, depth: usize) -> Option<i64> {
        let value = match self {
            Expr::Const(value) => value,
            Expr::Column(i) => scope.row.get(*i)?,
            Expr::Param(i) => env.params.get(*i)?,
            Expr::Call(call) if depth > 0 => return call.quick_int(scope, env, depth - 1),
            _ => return None,
        };
        if let Value::Int64(n) = value { Some(*n) } else { None }
    }

    fn eval_more<'v>(&'v self, scope: &Scope<'v>, env: &'v Env<'v>) -> Result<Cow<'v, Value>> {
        if stack::is_low() {
            return stack::grow(|| self.eval_more(scope, env));
        }
        Ok(match self {
            Expr::Const(value) => Cow::Borrowed(value),
            Expr::Column(i) => Cow::Borrowed(scope.row.get(*i).ok_or_else(|| internal("no such column"))?),
            Expr::Outer { level, index } => {
                Cow::Borrowed(scope.outer(*level).get(*index).ok_or_else(|| internal("no such outer column"))?)
            }
            Expr::Param(i) => {
                let missing = || DovetailError::sql("08P01", format!("there is no parameter ${}", i + 1));
                Cow::Borrowed(env.params.get(*i).ok_or_else(missing)?)
            }
            Expr::Call(call) => match &call.args[..] {
                [] => call.call(&[], env)?,
                [a] => call.call(&[a.eval(scope, env)?], env)?,
                [a, b] => {
                    let (a, b) = (a.eval(scope, env)?, b.eval(scope, env)?);
                    if let (Some(op), Value::Int64(x), Value::Int64(y)) = (call.function.0.arithmetic, &*a, &*b) {
                        if let Some(n) = op.apply(*x, *y, &call.ret) {
                            return Ok(Cow::Owned(Value::Int64(n)));
                        }
                    }
                    call.call(&[a, b], env)?
                }
                [a, b, c] => call.call(&[a.eval(scope, env)?, b.eval(scope, env)?, c.eval(scope, env)?], env)?,
                args => call.call(&args.iter().map(|a| a.eval(scope, env)).collect::<Result<Vec<_>>>()?, env)?,
            },
            Expr::Cast { expr, to: to @ (SqlType::Int2 | SqlType::Int4 | SqlType::Int8), from, explicit } if from.is_string() => {
                // Without making a text of a number in a document first.
                if let Expr::Call(call) = &**expr {
                    if let ("->>", [document, key], SqlType::Jsonb) = (call.function.0.name, &call.args[..], &call.types[0]) {
                        let (document, key) = (document.eval(scope, env)?, key.eval(scope, env)?);
                        if let Some(n) = crate::func::json::whole_field(&document, &key, to, env) {
                            return Ok(Cow::Owned(n));
                        }
                        let text = call.call(&[document, key], env)?.into_owned();
                        return Ok(Cow::Owned(if matches!(text, Value::Null) { text } else { cast(text, from, to, *explicit, env)? }));
                    }
                }
                match expr.eval(scope, env)? {
                    value if matches!(*value, Value::Null) => value,
                    value => Cow::Owned(cast(value.into_owned(), from, to, *explicit, env)?),
                }
            }
            Expr::Cast { expr, from: from @ SqlType::Numeric(_), to: to @ SqlType::Float8, explicit } if expr.is_product() => {
                let Expr::Call(call) = &**expr else { return Err(internal("a product is a call")) };
                let [a, b] = &call.args[..] else { return Err(internal("a product has two factors")) };
                let (a, b) = (a.eval(scope, env)?, b.eval(scope, env)?);
                if let (Value::Decimal(x), Value::Decimal(y)) = (&*a, &*b) {
                    if let Some(n) = x.mul_to_f64(y) {
                        return Ok(Cow::Owned(Value::Float64(n)));
                    }
                }
                match call.call(&[a, b], env)? {
                    value if matches!(*value, Value::Null) => value,
                    value => Cow::Owned(cast(value.into_owned(), from, to, *explicit, env)?),
                }
            }
            Expr::Cast { expr, from, to, explicit } => match expr.eval(scope, env)? {
                value if matches!(*value, Value::Null) => value,
                value => Cow::Owned(sized(cast(value.into_owned(), from, to, *explicit, env)?)?),
            },
            Expr::Compare { .. }
            | Expr::And(_)
            | Expr::Or(_)
            | Expr::Not(_)
            | Expr::IsNull { .. }
            | Expr::IsBool { .. }
            | Expr::Distinct { .. }
            | Expr::InList { .. }
            | Expr::InArray { .. }
            | Expr::Quantified { .. } => from_truth(self.test(scope, env)?),
            Expr::Let { value, body } => {
                let row = [value.eval(scope, env)?.into_owned()];
                Cow::Owned(eval_owned(body, &Scope::new(&row, Some(scope)), env)?)
            }
            Expr::Case { whens, otherwise } => {
                for (when, then) in whens {
                    if when.test(scope, env)? == Some(true) {
                        return then.eval(scope, env);
                    }
                }
                otherwise.eval(scope, env)?
            }
            Expr::JsonSearch(search) => search.eval(scope, env)?,
            Expr::Coalesce(items) => {
                for item in items {
                    let value = item.eval(scope, env)?;
                    if !matches!(*value, Value::Null) {
                        return Ok(value);
                    }
                }
                Cow::Owned(Value::Null)
            }
            Expr::Extreme { items, greatest, blanks } => {
                    let order = |a: &Value, b: &Value| match (a, b) {
                        (Value::Text(a), Value::Text(b)) if *blanks => a.trim_end_matches(' ').cmp(b.trim_end_matches(' ')),
                        _ => compare(a, b),
                    };
                let mut best: Cow<Value> = Cow::Owned(Value::Null);
                for item in items {
                    let value = item.eval(scope, env)?;
                    // The first one of equal values stays.
                    let wanted = if *greatest { Ordering::Greater } else { Ordering::Less };
                    if !matches!(*value, Value::Null) && (*best == Value::Null || order(&value, &best) == wanted) {
                        best = value;
                    }
                }
                best
            }
            Expr::Array { items, item, nested } => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(item.eval(scope, env)?.into_owned());
                }
                let read = |v: &Value| match v {
                    Value::Array(bytes) => Array::read(bytes, item),
                    _ => Ok(Array::default()),
                };
                let array = match nested {
                    true => Array::nest(values.iter().map(read).collect::<Result<_>>()?)?,
                    false => Array::from_items(values),
                };
                Cow::Owned(array.into_value())
            }
            Expr::Record { items, types } => {
                let mut out = String::from("(");
                for (i, (item, ty)) in items.iter().zip(types).enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let value = item.eval(scope, env)?;
                    if !matches!(*value, Value::Null) {
                        push_record_field(&value_text(&value, ty, env), &mut out)?;
                    }
                }
                out.push(')');
                Cow::Owned(Value::Text(out))
            }
            Expr::Subscript { array, item, indexes } => {
                let array = array.eval(scope, env)?;
                let Value::Array(bytes) = &*array else { return Ok(Cow::Owned(Value::Null)) };
                let mut positions = vec![];
                for index in indexes {
                    match &*index.eval(scope, env)? {
                        Value::Int64(n) => positions.push(*n),
                        _ => return Ok(Cow::Owned(Value::Null)),
                    }
                }
                Cow::Owned(arrays::subscript(&Array::read(bytes, item)?, &positions))
            }
            Expr::Slice { array, item, bounds } => {
                let array = array.eval(scope, env)?;
                let Value::Array(bytes) = &*array else { return Ok(Cow::Owned(Value::Null)) };
                let mut positions = vec![];
                for (low, high) in bounds {
                    let mut ends = [None, None];
                    for (end, bound) in ends.iter_mut().zip([low, high]) {
                        let Some(bound) = bound else { continue };
                        match &*bound.eval(scope, env)? {
                            Value::Int64(n) => *end = Some(*n),
                            _ => return Ok(Cow::Owned(Value::Null)),
                        }
                    }
                    positions.push((ends[0], ends[1]));
                }
                Cow::Owned(arrays::slice(&Array::read(bytes, item)?, &positions).into_value())
            }
            Expr::Subquery(query) => query.eval(scope, env)?,
            Expr::Grouping { column, values } => match scope.row.get(*column) {
                Some(Value::Int64(set)) => Cow::Owned(Value::Int64(values[*set as usize])),
                _ => return Err(internal("no grouping set")),
            },
            Expr::AggregateRef(_) | Expr::WindowRef(_) | Expr::SetRef(_) => return Err(internal("unplaced function")),
        })
    }

    /// The value of a condition, `None` for NULL.
    pub fn test(&self, scope: &Scope, env: &Env) -> Result<Option<bool>> {
        if stack::is_low() {
            return stack::grow(|| self.test(scope, env));
        }
        match self {
            Expr::Compare { op, left, right } => {
                if let Some(x) = left.quick_int(scope, env, QUICK_DEPTH) {
                    if let Some(y) = right.quick_int(scope, env, QUICK_DEPTH) {
                        return Ok(Some(op.holds(x.cmp(&y))));
                    }
                }
                let left = left.eval(scope, env)?;
                if matches!(*left, Value::Null) {
                    return Ok(None);
                }
                let right = right.eval(scope, env)?;
                Ok((!matches!(*right, Value::Null)).then(|| op.holds(compare(&left, &right))))
            }
            Expr::And(items) => quantify(items.iter().map(|e| e.test(scope, env)), true),
            Expr::Or(items) => quantify(items.iter().map(|e| e.test(scope, env)), false),
            Expr::Not(expr) => Ok(expr.test(scope, env)?.map(|b| !b)),
            Expr::IsNull { expr, negated } => Ok(Some((*expr.eval(scope, env)? == Value::Null) != *negated)),
            Expr::IsBool { expr, value, negated } => Ok(Some((expr.test(scope, env)? == *value) != *negated)),
            Expr::Distinct { left, right, negated } => {
                let (left, right) = (left.eval(scope, env)?, right.eval(scope, env)?);
                Ok(Some(compare_nullable(&left, &right).is_ne() != *negated))
            }
            Expr::InList { expr, items, id } => {
                let value = expr.eval(scope, env)?;
                if let Some(id) = id {
                    let set = env.set(*id, || {
                        let values = items.iter().map(|e| Ok(e.eval(scope, env)?.into_owned()));
                        values.collect::<Result<Vec<_>>>()
                    })?;
                    return Ok(set.contains(&[value]));
                }
                if *value == Value::Null {
                    return Ok(None);
                }
                let equal = |e: &Expr| {
                    let item = e.eval(scope, env)?;
                    Ok((*item != Value::Null).then(|| compare(&value, &item).is_eq()))
                };
                quantify(items.iter().map(equal), false)
            }
            Expr::InArray { expr, array, item, id } => {
                let value = expr.eval(scope, env)?;
                let array = array.eval(scope, env)?;
                let Value::Array(bytes) = &*array else { return Ok(None) };
                if let Some(id) = id {
                    return Ok(env.set(*id, || Ok(Array::read(bytes, item)?.items))?.contains(&[value]));
                }
                let mut set = ValueSet::default();
                Array::read(bytes, item)?.items.iter().for_each(|v| set.add(std::slice::from_ref(v)));
                Ok(set.contains(&[value]))
            }
            Expr::Quantified { left, array, item, test, all } => {
                let left = left.eval(scope, env)?.into_owned();
                let array = array.eval(scope, env)?;
                let Value::Array(bytes) = &*array else { return Ok(None) };
                let mut row = vec![left, Value::Null];
                let results = Array::read(bytes, item)?.items.into_iter().map(|value| {
                    row[1] = value;
                    test.test(&Scope::new(&row, Some(scope)), env)
                });
                quantify(results, *all)
            }
            Expr::Column(i) => to_truth(&scope.row[*i]),
            _ => to_truth(&*self.eval(scope, env)?),
        }
    }
}

/// How deep [`Expr::quick_int`] looks into a calculation.
const QUICK_DEPTH: usize = 4;

impl Call {
    fn quick_int(&self, scope: &Scope, env: &Env, depth: usize) -> Option<i64> {
        let op = self.function.0.arithmetic?;
        let [a, b] = &self.args[..] else { return None };
        op.apply(a.quick_int(scope, env, depth)?, b.quick_int(scope, env, depth)?, &self.ret)
    }
}

/// For results that must not refer to a row that ends here.
pub fn eval_owned(expr: &Expr, scope: &Scope, env: &Env) -> Result<Value> {
    Ok(expr.eval(scope, env)?.into_owned())
}

impl Env<'_> {
    /// If a hash table should take the place of an index that can be used `limit` times. It is asked
    /// for once only, as the table can fail.
    pub(crate) fn is_table_worth_it(&self, id: usize, limit: u64) -> bool {
        let mut lookups = self.lookups.borrow_mut();
        let count = lookups.entry(id).or_default();
        *count += 1;
        *count == limit || self.tables.borrow().contains_key(&id)
    }

    /// How many more rows a join may look up in an index in place of making the hash table with this number.
    pub(crate) fn lookups_left(&self, id: Option<usize>, most: usize) -> usize {
        let Some(id) = id else { return most };
        if self.tables.borrow().contains_key(&id) {
            return 0;
        }
        most.saturating_sub(self.lookups.borrow().get(&id).copied().unwrap_or(0) as usize)
    }

    pub(crate) fn count_lookups(&self, id: Option<usize>, count: usize) {
        if let Some(id) = id {
            *self.lookups.borrow_mut().entry(id).or_default() += count as u64;
        }
    }

    /// The set with this number, which `items` gives the first time.
    fn set(&self, id: usize, items: impl FnOnce() -> Result<Vec<Value>>) -> Result<Rc<ValueSet>> {
        if let Some(set) = self.sets.borrow().get(&id) {
            return Ok(set.clone());
        }
        let mut set = ValueSet::default();
        items()?.iter().for_each(|v| set.add(std::slice::from_ref(v)));
        let set = Rc::new(set);
        self.sets.borrow_mut().insert(id, set.clone());
        Ok(set)
    }
}

impl Subquery {
    fn eval<'v>(&'v self, scope: &Scope<'v>, env: &'v Env<'v>) -> Result<Cow<'v, Value>> {
        let answer = self.answer(scope, env)?;
        Ok(match (&self.kind, &*answer) {
            (_, Answer::One(value)) => Cow::Owned(value.clone()),
            (SubqueryKind::In(left), Answer::Set(set)) => {
                let left = left.iter().map(|e| e.eval(scope, env)).collect::<Result<Vec<_>>>()?;
                from_truth(set.contains(&left))
            }
            (SubqueryKind::Quantified { test, all }, Answer::Rows(rows)) => {
                from_truth(quantify(rows.iter().map(|row| test.test(&Scope::new(row, Some(scope)), env)), *all)?)
            }
            _ => return Err(internal("wrong result of a subquery")),
        })
    }

    fn answer(&self, scope: &Scope, env: &Env) -> Result<Rc<Answer>> {
        /// After this many lookups it is known if results are used again.
        const TRIAL: usize = 1000;
        const MAX_ANSWERS: usize = 20_000;
        if !self.cached {
            return self.run(scope, env).map(Rc::new);
        }
        let mut key = vec![];
        for (level, index) in &self.outer {
            push_key(scope.outer(*level).get(*index).ok_or_else(|| internal("no such outer column"))?, &mut key);
        }
        {
            let mut subqueries = env.subqueries.borrow_mut();
            let memo = subqueries.entry(self.id).or_default();
            memo.lookups += 1;
            if let Some(answer) = memo.answers.get(&key) {
                memo.hits += 1;
                return Ok(answer.clone());
            }
        }
        let answer = Rc::new(self.run(scope, env)?);
        let mut subqueries = env.subqueries.borrow_mut();
        let memo = subqueries.entry(self.id).or_default();
        if memo.lookups > TRIAL && memo.hits * 10 < memo.lookups || memo.answers.len() >= MAX_ANSWERS {
            memo.answers.clear();
        }
        memo.answers.insert(key, answer.clone());
        Ok(answer)
    }

    fn run(&self, scope: &Scope, env: &Env) -> Result<Answer> {
        let mut rows = vec![];
        let mut found = false;
        let mut set = ValueSet::default();
        exec::run(&self.plan, Some(scope), env, true, &mut |row| {
            match &self.kind {
                SubqueryKind::Exists => {
                    found = true;
                    return Ok(false);
                }
                SubqueryKind::Scalar if !rows.is_empty() => {
                    return Err(DovetailError::sql("21000", "more than one row returned by a subquery used as an expression"));
                }
                SubqueryKind::In(_) => set.add(row),
                _ => rows.push(std::mem::take(row)),
            }
            Ok(true)
        })?;
        let first = |row: Row| row.into_iter().next().unwrap_or(Value::Null);
        Ok(match &self.kind {
            SubqueryKind::Exists => Answer::One(Value::Bool(found)),
            SubqueryKind::Scalar => Answer::One(rows.pop().map_or(Value::Null, first)),
            SubqueryKind::Array { nested: None } => Answer::One(Array::from_items(rows.into_iter().map(first).collect()).into_value()),
            SubqueryKind::Array { nested: Some(item) } => {
                let read = |row: Row| match first(row) {
                    Value::Array(bytes) => Array::read(&bytes, item),
                    _ => Ok(Array::default()),
                };
                Answer::One(Array::nest(rows.into_iter().map(read).collect::<Result<_>>()?)?.into_value())
            }
            SubqueryKind::In(_) => Answer::Set(set),
            SubqueryKind::Quantified { .. } => Answer::Rows(rows),
        })
    }
}
