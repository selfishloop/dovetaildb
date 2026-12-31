//! What the analyzer makes of a query and the executor runs.
//!
//! All tables of one FROM clause write into one row, each into slots of its own, so that joins can
//! run in any order. Every subquery has rows of its own and sees those around it as `Outer`.

use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;

use dovetail_common::stack;
use dovetail_common::{SqlType, Value};
use dovetail_sql::{CheckOption, FrameExclude, FrameUnits, LockWait, RowLock, SelectStmt};

use crate::func::aggregate::{Aggregate, WindowFunction};
use crate::func::{Function, Kind, Volatility};

pub type Row = Vec<Value>;

// ---------------------------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TableColumn {
    pub name: String,
    pub ty: SqlType,
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IndexKind {
    BTree,
    /// Over the text at a path in a JSON column.
    JsonPath(String),
    Gin,
    FullText,
}

#[derive(Debug, Clone)]
pub struct Index {
    pub name: String,
    pub kind: IndexKind,
    /// Numbers of columns, or [`EXPRESSION`] and more for those of `Table::expressions`.
    pub columns: Vec<usize>,
    pub unique: bool,
    /// Of a `DEFERRABLE` constraint. `unique` is false then, since there may be equal rows for a while.
    pub is_deferrable: bool,
    /// The condition of a partial index, over the columns of the table.
    pub predicate: Option<dovetail_sql::Expr>,
    /// The parts of `predicate`, for a table whose columns are in slots from 0.
    pub condition: Vec<Expr>,
}

/// The number of the first expression among the columns of an index. No table has so many columns.
pub const EXPRESSION: usize = 1 << 20;

pub struct Table {
    pub name: String,
    pub oid: i64,
    pub columns: Vec<TableColumn>,
    /// What indexes hold that is not a column, with its type, for columns in slots from 0.
    pub expressions: Vec<(Expr, SqlType)>,
    /// The integer column that is the key of the rows in storage.
    pub key: Option<usize>,
    pub primary_key: Vec<usize>,
    pub indexes: Vec<Index>,
    pub is_materialized: bool,
    /// About how many rows there are.
    pub rows: u64,
    /// What the database needs to find the rows.
    pub handle: Arc<dyn Any + Send + Sync>,
}

impl Table {
    /// The type of a column of an index.
    pub fn type_of(&self, column: usize) -> &SqlType {
        match column.checked_sub(EXPRESSION) {
            Some(i) => &self.expressions[i].1,
            None => &self.columns[column].ty,
        }
    }
}

impl std::fmt::Debug for Table {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Table({})", self.name)
    }
}

pub enum Relation {
    Table(Arc<Table>),
    View { columns: Vec<String>, query: Arc<SelectStmt>, check: Option<CheckOption> },
}

/// An end of a range, and if the end itself is part of it.
pub type Limit<T> = Option<(T, bool)>;

/// How to find the rows of a table. The rows may include some that do not match.
#[derive(Debug, Clone, PartialEq)]
pub enum Access<T> {
    All,
    /// The keys of single rows.
    Keys(Vec<T>),
    /// All items of an array are keys.
    KeyArray(T),
    KeyRange { low: Limit<T>, high: Limit<T> },
    /// The first columns of an index are equal to values, and the next one is in a range.
    Index { index: usize, equal: Vec<T>, low: Limit<T>, high: Limit<T> },
    /// The only or first column of an index is one of several values.
    IndexKeys { index: usize, values: Vec<T> },
    IndexArray { index: usize, array: T },
    /// The document contains this one.
    Contains { index: usize, value: T },
    /// The document has one of the keys, or all.
    HasKeys { index: usize, keys: T, all: bool },
    /// Rows that match a full-text query.
    Search { index: usize, query: T },
}

/// The order in which a table must give its rows: by its key in storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Order {
    pub descending: bool,
}

// ---------------------------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------------------------

/// A function of the table in [`crate::func`].
#[derive(Clone, Copy)]
pub struct FunctionRef(pub &'static Function);

impl PartialEq for FunctionRef {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl std::fmt::Debug for FunctionRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CompareOp {
    pub fn holds(self, order: std::cmp::Ordering) -> bool {
        match self {
            CompareOp::Eq => order.is_eq(),
            CompareOp::Ne => order.is_ne(),
            CompareOp::Lt => order.is_lt(),
            CompareOp::Le => order.is_le(),
            CompareOp::Gt => order.is_gt(),
            CompareOp::Ge => order.is_ge(),
        }
    }

    /// The operator for exchanged sides.
    pub fn flipped(self) -> CompareOp {
        match self {
            CompareOp::Lt => CompareOp::Gt,
            CompareOp::Le => CompareOp::Ge,
            CompareOp::Gt => CompareOp::Lt,
            CompareOp::Ge => CompareOp::Le,
            same => same,
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            CompareOp::Eq => "=",
            CompareOp::Ne => "<>",
            CompareOp::Lt => "<",
            CompareOp::Le => "<=",
            CompareOp::Gt => ">",
            CompareOp::Ge => ">=",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub function: FunctionRef,
    pub args: Vec<Expr>,
    pub types: Vec<SqlType>,
    pub ret: SqlType,
}

#[derive(Debug, PartialEq)]
pub enum Expr {
    Const(Value),
    /// A slot of the current row.
    Column(usize),
    /// A slot of the row `level` queries further out.
    Outer { level: usize, index: usize },
    Param(usize),
    Call(Box<Call>),
    Cast { expr: Box<Expr>, from: SqlType, to: SqlType, explicit: bool },
    /// Both sides have the same type.
    Compare { op: CompareOp, left: Box<Expr>, right: Box<Expr> },
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    IsNull { expr: Box<Expr>, negated: bool },
    IsBool { expr: Box<Expr>, value: Option<bool>, negated: bool },
    /// `IS DISTINCT FROM`, or `IS NOT DISTINCT FROM` if negated.
    Distinct { left: Box<Expr>, right: Box<Expr>, negated: bool },
    /// The set of items is kept under `id` if they do not depend on the row.
    InList { expr: Box<Expr>, items: Vec<Expr>, id: Option<usize> },
    /// `expr = ANY(array)`
    InArray { expr: Box<Expr>, array: Box<Expr>, item: SqlType, id: Option<usize> },
    /// `left op ANY(array)`, or `ALL`. For `test`, the row is the left side and an item.
    Quantified { left: Box<Expr>, array: Box<Expr>, item: SqlType, test: Box<Expr>, all: bool },
    /// Evaluates `value` once and `body` with a row that has only this value.
    Let { value: Box<Expr>, body: Box<Expr> },
    Case { whens: Vec<(Expr, Expr)>, otherwise: Box<Expr> },
    Coalesce(Vec<Expr>),
    /// `GREATEST` or `LEAST`
    /// With `blanks`, those at the end of a text do not count.
    Extreme { items: Vec<Expr>, greatest: bool, blanks: bool },
    /// `nested` if the items are arrays themselves.
    Array { items: Vec<Expr>, item: SqlType, nested: bool },
    /// A row as text: `(1,"a b")`
    Record { items: Vec<Expr>, types: Vec<SqlType> },
    Subscript { array: Box<Expr>, item: SqlType, indexes: Vec<Expr> },
    Slice { array: Box<Expr>, item: SqlType, bounds: Vec<(Option<Expr>, Option<Expr>)> },
    Subquery(Box<Subquery>),
    JsonSearch(Box<JsonSearch>),
    /// For the number of the grouping set in a column, one of the values.
    Grouping { column: usize, values: Vec<i64> },
    // Places for results of later steps, only during the analysis.
    AggregateRef(usize),
    WindowRef(usize),
    SetRef(usize),
}

/// By hand, because it calls itself and must not use up the stack.
impl Clone for Expr {
    fn clone(&self) -> Self {
        if stack::is_low() {
            return stack::grow(|| self.clone());
        }
        match self {
            Expr::Const(a) => Expr::Const(a.clone()),
            Expr::Column(a) => Expr::Column(a.clone()),
            Expr::Outer { level, index } => Expr::Outer { level: level.clone(), index: index.clone() },
            Expr::Param(a) => Expr::Param(a.clone()),
            Expr::Call(a) => Expr::Call(a.clone()),
            Expr::Cast { expr, from, to, explicit } => Expr::Cast { expr: expr.clone(), from: from.clone(), to: to.clone(), explicit: explicit.clone() },
            Expr::Compare { op, left, right } => Expr::Compare { op: op.clone(), left: left.clone(), right: right.clone() },
            Expr::And(a) => Expr::And(a.clone()),
            Expr::Or(a) => Expr::Or(a.clone()),
            Expr::Not(a) => Expr::Not(a.clone()),
            Expr::IsNull { expr, negated } => Expr::IsNull { expr: expr.clone(), negated: negated.clone() },
            Expr::IsBool { expr, value, negated } => Expr::IsBool { expr: expr.clone(), value: value.clone(), negated: negated.clone() },
            Expr::Distinct { left, right, negated } => Expr::Distinct { left: left.clone(), right: right.clone(), negated: negated.clone() },
            Expr::InList { expr, items, id } => Expr::InList { expr: expr.clone(), items: items.clone(), id: id.clone() },
            Expr::InArray { expr, array, item, id } => Expr::InArray { expr: expr.clone(), array: array.clone(), item: item.clone(), id: id.clone() },
            Expr::Quantified { left, array, item, test, all } => Expr::Quantified { left: left.clone(), array: array.clone(), item: item.clone(), test: test.clone(), all: all.clone() },
            Expr::Let { value, body } => Expr::Let { value: value.clone(), body: body.clone() },
            Expr::Case { whens, otherwise } => Expr::Case { whens: whens.clone(), otherwise: otherwise.clone() },
            Expr::Coalesce(a) => Expr::Coalesce(a.clone()),
            Expr::Extreme { items, greatest, blanks } => Expr::Extreme { blanks: blanks.clone(), items: items.clone(), greatest: greatest.clone() },
            Expr::Array { items, item, nested } => Expr::Array { items: items.clone(), item: item.clone(), nested: nested.clone() },
            Expr::Record { items, types } => Expr::Record { items: items.clone(), types: types.clone() },
            Expr::Subscript { array, item, indexes } => Expr::Subscript { array: array.clone(), item: item.clone(), indexes: indexes.clone() },
            Expr::Slice { array, item, bounds } => Expr::Slice { array: array.clone(), item: item.clone(), bounds: bounds.clone() },
            Expr::Subquery(a) => Expr::Subquery(a.clone()),
            Expr::JsonSearch(a) => Expr::JsonSearch(a.clone()),
            Expr::Grouping { column, values } => Expr::Grouping { column: column.clone(), values: values.clone() },
            Expr::AggregateRef(a) => Expr::AggregateRef(a.clone()),
            Expr::WindowRef(a) => Expr::WindowRef(a.clone()),
            Expr::SetRef(a) => Expr::SetRef(a.clone()),
        }
    }
}

/// `JSON_EXISTS`, `JSON_VALUE` or `JSON_QUERY`
#[derive(Debug, Clone, PartialEq)]
pub struct JsonSearch {
    pub kind: SearchKind,
    /// The document, the path, and an object with the variables or NULL.
    pub args: [Expr; 3],
    pub ty: SqlType,
    /// What it gives if nothing is found or something goes wrong; `None` is an error.
    pub on_empty: Option<Expr>,
    pub on_error: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SearchKind {
    Exists,
    /// One value that is no array or object.
    Value,
    Query { wraps_many: bool, wraps_one: bool, omit_quotes: bool },
}

impl JsonSearch {
    /// If the result can change with the time zone of the session.
    fn needs_session(&self) -> bool {
        let is_known = match &self.args[1] {
            Expr::Const(Value::Text(path)) => !path.contains("_tz") && !(path.contains("datetime") && path.contains('?')),
            _ => false,
        };
        !is_known || matches!(self.ty, SqlType::TimestampTz(_)) || self.ty.is_oid()
    }
}

#[derive(Debug, Clone)]
pub struct Subquery {
    /// Under which results are kept.
    pub id: usize,
    pub kind: SubqueryKind,
    pub plan: Plan,
    /// The columns around it that it uses, as levels from the row in which it stands (0).
    pub outer: Vec<(usize, usize)>,
    /// False if the result can change while the columns stay the same.
    pub cached: bool,
}

impl PartialEq for Subquery {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubqueryKind {
    Scalar,
    Exists,
    /// `nested` is the type of the items if the values are arrays themselves.
    Array { nested: Option<SqlType> },
    /// The left sides have the types of the columns.
    In(Vec<Expr>),
    /// `test` sees a row of the subquery as its own and the one around as `Outer` 1.
    Quantified { test: Expr, all: bool },
}

pub fn truth(b: bool) -> Expr {
    Expr::Const(Value::Bool(b))
}

impl Expr {
    /// Combines conditions, leaving out those that are always true.
    pub fn all(conditions: Vec<Expr>) -> Option<Expr> {
        let mut parts: Vec<Expr> = conditions.into_iter().filter(|c| *c != truth(true)).collect();
        if parts.len() > 1 { Some(Expr::And(parts)) } else { parts.pop() }
    }

    /// The conditions that must all be true for this one to be true.
    pub fn split(self, out: &mut Vec<Expr>) {
        if stack::is_low() {
            return stack::grow(|| self.split(out));
        }
        match self {
            Expr::And(parts) => parts.into_iter().for_each(|p| p.split(out)),
            other => out.push(other),
        }
    }

    /// Calls `f` for the expressions directly inside, with the number of rows that lie between.
    pub fn children<'e>(&'e self, f: &mut dyn FnMut(&'e Expr, usize)) {
        match self {
            Expr::Const(_)
            | Expr::Column(_)
            | Expr::Outer { .. }
            | Expr::Param(_)
            | Expr::Grouping { .. }
            | Expr::AggregateRef(_)
            | Expr::WindowRef(_)
            | Expr::SetRef(_) => {}
            Expr::Call(call) => call.args.iter().for_each(|e| f(e, 0)),
            Expr::Cast { expr, .. } | Expr::Not(expr) | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => f(expr, 0),
            Expr::Compare { left, right, .. } | Expr::Distinct { left, right, .. } => {
                f(left, 0);
                f(right, 0);
            }
            Expr::And(items) | Expr::Or(items) | Expr::Coalesce(items) => items.iter().for_each(|e| f(e, 0)),
            Expr::Extreme { items, .. } | Expr::Array { items, .. } | Expr::Record { items, .. } => {
                items.iter().for_each(|e| f(e, 0));
            }
            Expr::InList { expr, items, .. } => {
                f(expr, 0);
                items.iter().for_each(|e| f(e, 0));
            }
            Expr::InArray { expr, array, .. } => {
                f(expr, 0);
                f(array, 0);
            }
            Expr::Quantified { left, array, test, .. } => {
                f(left, 0);
                f(array, 0);
                f(test, 1);
            }
            Expr::Let { value, body } => {
                f(value, 0);
                f(body, 1);
            }
            Expr::Case { whens, otherwise } => {
                for (when, then) in whens {
                    f(when, 0);
                    f(then, 0);
                }
                f(otherwise, 0);
            }
            Expr::Subscript { array, indexes, .. } => {
                f(array, 0);
                indexes.iter().for_each(|e| f(e, 0));
            }
            Expr::Slice { array, bounds, .. } => {
                f(array, 0);
                bounds.iter().flat_map(|(low, high)| low.iter().chain(high)).for_each(|e| f(e, 0));
            }
            Expr::Subquery(q) => {
                match &q.kind {
                    SubqueryKind::In(left) => left.iter().for_each(|e| f(e, 0)),
                    SubqueryKind::Quantified { test, .. } => f(test, 1),
                    _ => {}
                }
                q.plan.exprs(&mut |e, depth| f(e, depth + 1));
            }
            Expr::JsonSearch(search) => search.args.iter().chain(&search.on_empty).chain(&search.on_error).for_each(|e| f(e, 0)),
        }
    }

    pub fn children_mut(&mut self, f: &mut dyn FnMut(&mut Expr, usize)) {
        match self {
            Expr::Const(_)
            | Expr::Column(_)
            | Expr::Outer { .. }
            | Expr::Param(_)
            | Expr::Grouping { .. }
            | Expr::AggregateRef(_)
            | Expr::WindowRef(_)
            | Expr::SetRef(_) => {}
            Expr::Call(call) => call.args.iter_mut().for_each(|e| f(e, 0)),
            Expr::Cast { expr, .. } | Expr::Not(expr) | Expr::IsNull { expr, .. } | Expr::IsBool { expr, .. } => f(expr, 0),
            Expr::Compare { left, right, .. } | Expr::Distinct { left, right, .. } => {
                f(left, 0);
                f(right, 0);
            }
            Expr::And(items) | Expr::Or(items) | Expr::Coalesce(items) => items.iter_mut().for_each(|e| f(e, 0)),
            Expr::Extreme { items, .. } | Expr::Array { items, .. } | Expr::Record { items, .. } => {
                items.iter_mut().for_each(|e| f(e, 0));
            }
            Expr::InList { expr, items, .. } => {
                f(expr, 0);
                items.iter_mut().for_each(|e| f(e, 0));
            }
            Expr::InArray { expr, array, .. } => {
                f(expr, 0);
                f(array, 0);
            }
            Expr::Quantified { left, array, test, .. } => {
                f(left, 0);
                f(array, 0);
                f(test, 1);
            }
            Expr::Let { value, body } => {
                f(value, 0);
                f(body, 1);
            }
            Expr::Case { whens, otherwise } => {
                for (when, then) in whens {
                    f(when, 0);
                    f(then, 0);
                }
                f(otherwise, 0);
            }
            Expr::Subscript { array, indexes, .. } => {
                f(array, 0);
                indexes.iter_mut().for_each(|e| f(e, 0));
            }
            Expr::Slice { array, bounds, .. } => {
                f(array, 0);
                bounds.iter_mut().flat_map(|(low, high)| low.iter_mut().chain(high)).for_each(|e| f(e, 0));
            }
            Expr::Subquery(q) => {
                match &mut q.kind {
                    SubqueryKind::In(left) => left.iter_mut().for_each(|e| f(e, 0)),
                    SubqueryKind::Quantified { test, .. } => f(test, 1),
                    _ => {}
                }
                q.plan.exprs_mut(&mut |e, depth| f(e, depth + 1));
            }
            Expr::JsonSearch(search) => search.args.iter_mut().chain(&mut search.on_empty).chain(&mut search.on_error).for_each(|e| f(e, 0)),
        }
    }

    /// Calls `f` for this expression and all inside it until it returns true.
    pub fn any(&self, f: &mut dyn FnMut(&Expr, usize) -> bool) -> bool {
        fn visit(e: &Expr, depth: usize, f: &mut dyn FnMut(&Expr, usize) -> bool) -> bool {
            if stack::is_low() {
                return stack::grow(|| visit(e, depth, f));
            }
            if f(e, depth) {
                return true;
            }
            let mut found = false;
            e.children(&mut |child, more| found = found || visit(child, depth + more, f));
            found
        }
        visit(self, 0, f)
    }

    /// Calls `f` for the slots of the current row that this expression uses, also inside subqueries.
    pub fn columns(&self, f: &mut dyn FnMut(usize)) {
        self.any(&mut |e, depth| {
            match e {
                Expr::Column(i) if depth == 0 => f(*i),
                Expr::Outer { level, index } if *level == depth => f(*index),
                _ => {}
            }
            false
        });
    }

    /// The columns of rows further out, with the levels as seen from the current row.
    pub fn outer_columns(&self, f: &mut dyn FnMut(usize, usize)) {
        self.any(&mut |e, depth| {
            match e {
                Expr::Outer { level, index } if *level > depth => f(level - depth, *index),
                _ => {}
            }
            false
        });
    }

    pub fn uses_row(&self) -> bool {
        let mut found = false;
        self.columns(&mut |_| found = true);
        found
    }

    pub fn is_volatile(&self) -> bool {
        let mut found = self.any(&mut |e, _| e.is_volatile_call());
        self.each_subquery(&mut |q| found = found || q.plan.has_volatile_step());
        found
    }

    fn is_volatile_call(&self) -> bool {
        matches!(self, Expr::Call(call) if call.function.0.volatility == Volatility::Volatile)
    }

    /// If a second copy costs next to nothing. Copies inside copies would double with each level.
    pub fn is_small(&self) -> bool {
        let mut left = 20;
        !self.any(&mut |_, _| {
            left -= 1;
            left == 0
        })
    }

    pub fn has_subquery(&self) -> bool {
        self.any(&mut |e, _| matches!(e, Expr::Subquery(_)))
    }

    /// If the expression always has the same value during a statement: no columns, nothing volatile.
    pub fn is_fixed(&self) -> bool {
        !self.any(&mut |e, _| match e {
            Expr::Column(_) | Expr::Outer { .. } | Expr::Subquery(_) => true,
            Expr::AggregateRef(_) | Expr::WindowRef(_) | Expr::SetRef(_) | Expr::Grouping { .. } => true,
            Expr::Call(call) => call.function.0.volatility == Volatility::Volatile,
            _ => false,
        })
    }

    /// If the evaluation needs nothing from the database, so that it may happen during a scan.
    pub fn is_pure(&self) -> bool {
        !self.any(&mut |e, _| match e {
            Expr::Subquery(_) => true,
            Expr::Call(call) => call.function.0.volatility != Volatility::Immutable,
            Expr::Cast { from, to, .. } => from.is_oid() || to.is_oid(),
            Expr::JsonSearch(search) => search.needs_session(),
            _ => false,
        })
    }

    /// If the value depends on nothing but the row, not even on a setting of the session such as the time
    /// zone. [`Self::is_pure`] tells less.
    pub fn is_immutable(&self) -> bool {
        fn is_stable(from: &SqlType, to: &SqlType) -> bool {
            use SqlType::*;
            let is_text = |ty: &SqlType| matches!(ty, Text | Varchar(_) | Char(_) | Name | Unknown);
            match (from, to) {
                (Array(a), Array(b)) => is_stable(a, b),
                (Array(_), to) if is_text(to) => true,
                (from, Array(_)) if is_text(from) => true,
                (TimestampTz(_), TimestampTz(_)) => false,
                (TimestampTz(_), _) | (_, TimestampTz(_)) => true,
                (Date | Timestamp(_), to) if is_text(to) => true,
                (from, Date | Timestamp(_) | Time(_) | Interval) if is_text(from) => true,
                (Enum(_), to) if is_text(to) => true,
                (from, Enum(_)) if is_text(from) => true,
                (from, to) => from.is_record() || to.is_record(),
            }
        }
        self.is_pure() && !self.any(&mut |e, _| matches!(e, Expr::Cast { from, to, .. } if is_stable(from, to)))
    }

    /// A slot of the row `depth` queries further out.
    pub fn at(depth: usize, index: usize) -> Expr {
        if depth == 0 { Expr::Column(index) } else { Expr::Outer { level: depth, index } }
    }

    /// The same expression for columns that start at another slot.
    pub fn moved(mut self, by: usize) -> Expr {
        self.replace(&mut |e, _| match e {
            Expr::Column(i) => Some(Expr::Column(i + by)),
            _ => None,
        });
        self
    }

    /// Calls `f` for the subqueries of this expression, but not for those inside them.
    pub fn each_subquery<'e>(&'e self, f: &mut dyn FnMut(&'e Subquery)) {
        if stack::is_low() {
            return stack::grow(|| self.each_subquery(f));
        }
        if let Expr::Subquery(q) = self {
            match &q.kind {
                SubqueryKind::In(left) => left.iter().for_each(|e| e.each_subquery(f)),
                SubqueryKind::Quantified { test, .. } => test.each_subquery(f),
                _ => {}
            }
            f(q);
        } else {
            self.children(&mut |child, _| child.each_subquery(f));
        }
    }

    /// Calls `f` for the subqueries of this expression, but not for those inside them.
    pub fn each_subquery_mut(&mut self, f: &mut dyn FnMut(&mut Subquery)) {
        if stack::is_low() {
            return stack::grow(|| self.each_subquery_mut(f));
        }
        if let Expr::Subquery(q) = self {
            match &mut q.kind {
                SubqueryKind::In(left) => left.iter_mut().for_each(|e| e.each_subquery_mut(f)),
                SubqueryKind::Quantified { test, .. } => test.each_subquery_mut(f),
                _ => {}
            }
            f(q);
        } else {
            self.children_mut(&mut |child, _| child.each_subquery_mut(f));
        }
    }

    /// Puts what `f` gives in place of an expression. It gets the number of rows in between.
    pub fn replace(&mut self, f: &mut dyn FnMut(&Expr, usize) -> Option<Expr>) {
        fn visit(e: &mut Expr, depth: usize, f: &mut dyn FnMut(&Expr, usize) -> Option<Expr>) {
            if stack::is_low() {
                return stack::grow(|| visit(e, depth, f));
            }
            match f(e, depth) {
                Some(other) => *e = other,
                None => e.children_mut(&mut |child, more| visit(child, depth + more, f)),
            }
        }
        visit(self, 0, f);
    }

    /// The same expression for use `by` rows further in.
    pub fn shifted(mut self, by: usize) -> Expr {
        if by > 0 {
            self.replace(&mut |e, depth| match e {
                Expr::Column(index) if depth == 0 => Some(Expr::Outer { level: by, index: *index }),
                Expr::Outer { level, index } if *level >= depth => Some(Expr::Outer { level: level + by, index: *index }),
                _ => None,
            });
        }
        self
    }
}

impl Plan {
    /// Lets the table give its rows in the order of `key`, if that is the key of its rows in storage.
    /// Returns if the plan gives its rows in this order now. Those with the same key are together, but
    /// a join may give several of them, which is only right if the key is the `only` one.
    pub(crate) fn read_in_order(&mut self, key: &Expr, descending: bool, only: bool) -> bool {
        match (self, key) {
            (Plan::Project { input, exprs }, Expr::Column(i)) => input.read_in_order(&exprs[*i], descending, only),
            (Plan::Filter { input, .. }, _) => input.read_in_order(key, descending, only),
            (Plan::Source { source, .. }, Expr::Column(slot)) => {
                let mut source = &mut **source;
                let mut by_right_rows = vec![];
                loop {
                    match source {
                        // These read the left side once, and give all partners of a row before the next one.
                        Source::Join(join) if only && matches!(join.kind, JoinKind::Inner | JoinKind::Left) => {
                            let Join { left, few, .. } = &mut **join;
                            if few.as_ref().is_some_and(|few| few.is_left) {
                                by_right_rows.push(few);
                            }
                            source = left;
                        }
                        Source::Filter { source: inner, .. } => source = inner,
                        Source::Scan(scan) => {
                            let is_key = scan.table.key.is_some_and(|column| scan.offset + column == *slot);
                            let is_scan = matches!(scan.access, Access::All | Access::KeyRange { .. });
                            if is_key && is_scan {
                                scan.order = Some(Order { descending });
                                // This would give the rows in the order of the other side.
                                by_right_rows.into_iter().for_each(|few| *few = None);
                            }
                            return is_key && is_scan;
                        }
                        _ => return false,
                    }
                }
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Sources: the FROM clause
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Scan {
    pub table: Arc<Table>,
    /// The slot of the first column.
    pub offset: usize,
    /// The numbers of the columns to read, first those that the filter needs.
    pub columns: Vec<usize>,
    pub filter_columns: usize,
    /// The slot for the key of the row in storage.
    pub key_slot: Option<usize>,
    pub access: Access<Expr>,
    pub order: Option<Order>,
    pub filter: Option<Expr>,
    /// What is left to do if the keys of an index on expressions show that their conditions hold.
    pub by_keys: Option<Box<ByKeys>>,
    /// If nothing that is done with a row needs the database, so that rows can be used where they are.
    pub in_place: bool,
}

/// How to read a table from the keys of an index alone, see [`Scan::by_keys`].
#[derive(Debug, Clone, PartialEq)]
pub struct ByKeys {
    pub columns: Vec<usize>,
    pub filter: Option<Expr>,
}

impl Scan {
    pub fn new(table: Arc<Table>, offset: usize) -> Scan {
        Scan { table, offset, columns: vec![], filter_columns: 0, key_slot: None, access: Access::All, order: None, filter: None, by_keys: None, in_place: false }
    }

    /// The parts of the filter without the search for words that `access` stands for. `None` if there is none.
    pub(crate) fn besides_search(&self) -> Option<Vec<&Expr>> {
        let Access::Search { index, query } = &self.access else { return None };
        let place = self.table.indexes[*index].columns[0];
        let document = match place.checked_sub(EXPRESSION) {
            Some(i) => self.table.expressions[i].0.clone().moved(self.offset),
            None => Expr::Column(self.offset + place),
        };
        let is_search = |e: &Expr| match e {
            Expr::Call(call) if matches!(call.function.0.name, "@@" | "ts_match_vq" | "ts_match_qv") => {
                matches!(&call.args[..], [a, b] if (*a == document && b == query) || (*b == document && a == query))
            }
            _ => false,
        };
        let parts = match self.filter.as_ref()? {
            Expr::And(parts) => &parts[..],
            one => std::slice::from_ref(one),
        };
        let others: Vec<&Expr> = parts.iter().filter(|e| !is_search(e)).collect();
        (others.len() < parts.len()).then_some(others)
    }
}

/// A call of a function that gives rows.
#[derive(Debug, Clone)]
pub struct SetCall {
    pub function: FunctionRef,
    pub args: Vec<Expr>,
    pub types: Vec<SqlType>,
    pub ret: SqlType,
    pub columns: Vec<(String, SqlType)>,
}

impl SetCall {
    /// If it only takes a value of the row apart, and needs nothing from the database for that. A row does not
    /// become as many as with `generate_series(1, x)`, so its page can stay locked meanwhile.
    fn takes_apart(&self) -> bool {
        const NAMES: [&str; 12] = [
            "__json_items", "unnest", "json_array_elements", "jsonb_array_elements", "json_array_elements_text", "jsonb_array_elements_text",
            "json_each", "jsonb_each", "json_each_text", "jsonb_each_text", "json_object_keys", "jsonb_object_keys",
        ];
        NAMES.contains(&self.function.0.name) && self.args.iter().all(Expr::is_pure)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

#[derive(Debug, Clone)]
pub struct Join {
    pub kind: JoinKind,
    pub left: Source,
    pub right: Source,
    /// Equal on both sides, by a hash table of the right side. Without them the right side runs once
    /// for every row of the left side.
    pub keys: Vec<(Expr, Expr)>,
    pub on: Option<Expr>,
    /// The slots that each side fills.
    pub left_slots: Vec<usize>,
    pub right_slots: Vec<usize>,
    /// The right side uses columns of the left one, so that it runs again for every row.
    pub dependent: bool,
    /// Under which the rows of the right side are kept, if they do not change during the statement.
    pub id: Option<usize>,
    /// Another way for a join with a hash table, if one side has only few rows.
    pub few: Option<Box<ByIndex>>,
}

/// Finds the partners of the rows of one side of a join in the other one by an index.
#[derive(Debug, Clone)]
pub struct ByIndex {
    /// The scan of a table, whose access path uses the slots of the other side.
    pub scan: Source,
    /// All conditions of the join.
    pub on: Option<Expr>,
    /// With more rows the hash table is less work.
    pub most: usize,
    /// The table is the left side, and the rows of the right side are in memory.
    pub is_left: bool,
}

#[derive(Debug)]
pub enum Source {
    /// One row without columns.
    Nothing,
    Scan(Box<Scan>),
    /// The rows of a query. It sees the row of this FROM clause as `Outer` 1, but only if `lateral`
    /// does this row have values.
    Query { plan: Box<Plan>, offset: usize, width: usize, filter: Option<Expr>, lateral: bool },
    /// Functions whose rows stand side by side.
    Functions { calls: Vec<SetCall>, ordinality: bool, offset: usize, filter: Option<Expr> },
    Join(Box<Join>),
    Filter { source: Box<Source>, condition: Expr },
    /// The rows of a source for which the keys have the values of the probes, by a hash table that is
    /// kept under `id`. The source does not depend on other rows. `direct` finds the same rows with an
    /// index, which is better for the first so many times.
    Lookup { source: Box<Source>, direct: Option<(Box<Source>, u64)>, keys: Vec<Expr>, probes: Vec<Expr>, slots: Vec<usize>, filter: Option<Expr>, id: usize },
}

/// By hand, because it calls itself and must not use up the stack.
impl Clone for Source {
    fn clone(&self) -> Self {
        if stack::is_low() {
            return stack::grow(|| self.clone());
        }
        match self {
            Source::Nothing => Source::Nothing,
            Source::Scan(a) => Source::Scan(a.clone()),
            Source::Query { plan, offset, width, filter, lateral } => Source::Query { plan: plan.clone(), offset: offset.clone(), width: width.clone(), filter: filter.clone(), lateral: lateral.clone() },
            Source::Functions { calls, ordinality, offset, filter } => Source::Functions { calls: calls.clone(), ordinality: ordinality.clone(), offset: offset.clone(), filter: filter.clone() },
            Source::Join(a) => Source::Join(a.clone()),
            Source::Filter { source, condition } => Source::Filter { source: source.clone(), condition: condition.clone() },
            Source::Lookup { source, direct, keys, probes, slots, filter, id } => Source::Lookup { source: source.clone(), direct: direct.clone(), keys: keys.clone(), probes: probes.clone(), slots: slots.clone(), filter: filter.clone(), id: id.clone() },
        }
    }
}

impl Join {
    /// If the right side only takes values of the left row apart, see [`SetCall::takes_apart`].
    pub fn takes_apart(&self) -> bool {
        fn of_plan(plan: &Plan) -> bool {
            match plan {
                Plan::Source { source, .. } => of_source(source),
                Plan::Filter { input, condition } => condition.is_pure() && of_plan(input),
                Plan::Project { input, exprs } => exprs.iter().all(Expr::is_pure) && of_plan(input),
                Plan::Truncate { input, .. } => of_plan(input),
                _ => false,
            }
        }
        fn of_source(source: &Source) -> bool {
            let is_pure = |e: &Option<Expr>| e.as_ref().is_none_or(Expr::is_pure);
            match source {
                Source::Functions { calls, filter, .. } => is_pure(filter) && calls.iter().all(SetCall::takes_apart),
                Source::Filter { source, condition } => condition.is_pure() && of_source(source),
                Source::Query { plan, filter, .. } => is_pure(filter) && of_plan(plan),
                // `JSON_TABLE` has its document in a query of one row. Two sides with many rows would be too much work.
                Source::Join(join) => join.dependent && join.kind == JoinKind::Inner && is_pure(&join.on) && is_one(&join.left) && of_source(&join.right),
                _ => false,
            }
        }
        fn is_one(source: &Source) -> bool {
            let Source::Query { plan, filter: None, .. } = source else { return false };
            let Plan::Project { input, exprs } = &**plan else { return false };
            matches!(&**input, Plan::Source { source, .. } if matches!(**source, Source::Nothing)) && exprs.iter().all(Expr::is_pure)
        }
        self.dependent && matches!(self.kind, JoinKind::Inner | JoinKind::Left) && self.on.as_ref().is_none_or(Expr::is_pure) && of_source(&self.right)
    }
}

impl Source {
    pub fn exprs<'e>(&'e self, f: &mut dyn FnMut(&'e Expr, usize)) {
        if stack::is_low() {
            return stack::grow(|| self.exprs(f));
        }
        match self {
            Source::Nothing => {}
            Source::Scan(scan) => {
                scan.access.exprs(&mut |e| f(e, 0));
                scan.filter.iter().for_each(|e| f(e, 0));
            }
            Source::Query { plan, filter, .. } => {
                plan.exprs(&mut |e, depth| f(e, depth + 1));
                filter.iter().for_each(|e| f(e, 0));
            }
            Source::Functions { calls, filter, .. } => {
                calls.iter().flat_map(|c| &c.args).chain(filter).for_each(|e| f(e, 0));
            }
            Source::Filter { source, condition } => {
                source.exprs(f);
                f(condition, 0);
            }
            Source::Join(join) => {
                join.left.exprs(f);
                join.right.exprs(f);
                join.keys.iter().flat_map(|(l, r)| [l, r]).chain(&join.on).for_each(|e| f(e, 0));
                if let Some(few) = &join.few {
                    few.scan.exprs(f);
                    few.on.iter().for_each(|e| f(e, 0));
                }
            }
            Source::Lookup { source, direct, keys, probes, filter, .. } => {
                source.exprs(f);
                direct.iter().for_each(|(scan, _)| scan.exprs(f));
                keys.iter().chain(probes).chain(filter).for_each(|e| f(e, 0));
            }
        }
    }

    fn exprs_mut(&mut self, f: &mut dyn FnMut(&mut Expr, usize)) {
        if stack::is_low() {
            return stack::grow(|| self.exprs_mut(f));
        }
        match self {
            Source::Nothing => {}
            Source::Scan(scan) => {
                scan.access.exprs_mut(&mut |e| f(e, 0));
                scan.filter.iter_mut().for_each(|e| f(e, 0));
            }
            Source::Query { plan, filter, .. } => {
                plan.exprs_mut(&mut |e, depth| f(e, depth + 1));
                filter.iter_mut().for_each(|e| f(e, 0));
            }
            Source::Functions { calls, filter, .. } => {
                calls.iter_mut().flat_map(|c| &mut c.args).chain(filter).for_each(|e| f(e, 0));
            }
            Source::Filter { source, condition } => {
                source.exprs_mut(f);
                f(condition, 0);
            }
            Source::Join(join) => {
                join.left.exprs_mut(f);
                join.right.exprs_mut(f);
                join.keys.iter_mut().flat_map(|(l, r)| [l, r]).chain(&mut join.on).for_each(|e| f(e, 0));
                if let Some(few) = &mut join.few {
                    few.scan.exprs_mut(f);
                    few.on.iter_mut().for_each(|e| f(e, 0));
                }
            }
            Source::Lookup { source, direct, keys, probes, filter, .. } => {
                source.exprs_mut(f);
                direct.iter_mut().for_each(|(scan, _)| scan.exprs_mut(f));
                keys.iter_mut().chain(probes).chain(filter).for_each(|e| f(e, 0));
            }
        }
    }
}

impl<T> Access<T> {
    pub fn exprs<'e>(&'e self, f: &mut dyn FnMut(&'e T)) {
        match self {
            Access::All => {}
            Access::Keys(items) | Access::IndexKeys { values: items, .. } => items.iter().for_each(f),
            Access::KeyArray(e)
            | Access::IndexArray { array: e, .. }
            | Access::Contains { value: e, .. }
            | Access::HasKeys { keys: e, .. }
            | Access::Search { query: e, .. } => f(e),
            Access::KeyRange { low, high } => low.iter().chain(high).for_each(|(e, _)| f(e)),
            Access::Index { equal, low, high, .. } => {
                equal.iter().for_each(&mut *f);
                low.iter().chain(high).for_each(|(e, _)| f(e));
            }
        }
    }

    pub fn exprs_mut(&mut self, f: &mut dyn FnMut(&mut T)) {
        match self {
            Access::All => {}
            Access::Keys(items) | Access::IndexKeys { values: items, .. } => items.iter_mut().for_each(f),
            Access::KeyArray(e)
            | Access::IndexArray { array: e, .. }
            | Access::Contains { value: e, .. }
            | Access::HasKeys { keys: e, .. }
            | Access::Search { query: e, .. } => f(e),
            Access::KeyRange { low, high } => low.iter_mut().chain(high).for_each(|(e, _)| f(e)),
            Access::Index { equal, low, high, .. } => {
                equal.iter_mut().for_each(&mut *f);
                low.iter_mut().chain(high).for_each(|(e, _)| f(e));
            }
        }
    }

    /// The same access with other operands.
    pub fn map<U>(&self, f: &mut dyn FnMut(&T) -> dovetail_common::Result<U>) -> dovetail_common::Result<Access<U>> {
        fn limit<T, U>(l: &Limit<T>, f: &mut dyn FnMut(&T) -> dovetail_common::Result<U>) -> dovetail_common::Result<Limit<U>> {
            l.as_ref().map(|(e, inclusive)| Ok((f(e)?, *inclusive))).transpose()
        }
        Ok(match self {
            Access::All => Access::All,
            Access::Keys(items) => Access::Keys(items.iter().map(f).collect::<Result<_, _>>()?),
            Access::KeyArray(e) => Access::KeyArray(f(e)?),
            Access::KeyRange { low, high } => Access::KeyRange { low: limit(low, f)?, high: limit(high, f)? },
            Access::Index { index, equal, low, high } => Access::Index {
                index: *index,
                equal: equal.iter().map(&mut *f).collect::<Result<_, _>>()?,
                low: limit(low, f)?,
                high: limit(high, f)?,
            },
            Access::IndexKeys { index, values } => {
                Access::IndexKeys { index: *index, values: values.iter().map(f).collect::<Result<_, _>>()? }
            }
            Access::IndexArray { index, array } => Access::IndexArray { index: *index, array: f(array)? },
            Access::Contains { index, value } => Access::Contains { index: *index, value: f(value)? },
            Access::HasKeys { index, keys, all } => Access::HasKeys { index: *index, keys: f(keys)?, all: *all },
            Access::Search { index, query } => Access::Search { index: *index, query: f(query)? },
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Plans
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct SortKey {
    pub expr: Expr,
    pub descending: bool,
    pub nulls_first: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AggregateCall {
    pub kind: Aggregate,
    pub args: Vec<Expr>,
    pub types: Vec<SqlType>,
    pub ret: SqlType,
    pub distinct: bool,
    pub order: Vec<SortKey>,
    pub filter: Option<Expr>,
}

/// One row per group: the keys, the results of the calls and the number of the grouping set.
#[derive(Debug, Clone)]
pub struct AggregatePlan {
    pub input: Plan,
    pub keys: Vec<Expr>,
    /// For each grouping set which keys it has. Without keys at all there is always one group.
    pub sets: Vec<Vec<bool>>,
    pub calls: Vec<AggregateCall>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WindowKind {
    Function(WindowFunction),
    Aggregate(Aggregate),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Bound {
    UnboundedPreceding,
    Preceding(Expr),
    CurrentRow,
    Following(Expr),
    UnboundedFollowing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub units: FrameUnits,
    pub start: Bound,
    pub end: Bound,
    pub exclude: FrameExclude,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub partition: Vec<Expr>,
    pub order: Vec<SortKey>,
    /// The type of the first order key, for frames by distance.
    pub order_type: SqlType,
    pub frame: Frame,
    /// For frames by distance, the values of the first order key at which the frame starts and ends.
    pub limits: [Option<Expr>; 2],
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowCall {
    pub kind: WindowKind,
    pub args: Vec<Expr>,
    pub types: Vec<SqlType>,
    pub ret: SqlType,
    pub filter: Option<Expr>,
    /// The number of its window.
    pub window: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetKind {
    Union,
    Intersect,
    Except,
}

#[derive(Debug)]
pub enum Plan {
    /// Rows with `width` slots.
    Source { source: Box<Source>, width: usize },
    Values(Vec<Vec<Expr>>),
    Filter { input: Box<Plan>, condition: Expr },
    Project { input: Box<Plan>, exprs: Vec<Expr> },
    /// Adds a column for every call. The calls give their rows side by side.
    ProjectSet { input: Box<Plan>, calls: Vec<SetCall> },
    Aggregate(Box<AggregatePlan>),
    /// Adds a column for every call.
    Window { input: Box<Plan>, windows: Vec<Window>, calls: Vec<WindowCall> },
    /// If only the first rows are needed, `limit` says how many.
    Sort { input: Box<Plan>, keys: Vec<SortKey>, limit: Vec<Expr> },
    /// The first of equal rows. The numbers are those of the columns in which blanks at the end do not count.
    Distinct(Box<Plan>, Vec<usize>),
    /// The first row for each value of the keys; the input is sorted by them.
    DistinctOn { input: Box<Plan>, keys: Vec<Expr> },
    /// With `ties`, also the rows that are equal to the last one by these keys.
    Limit { input: Box<Plan>, limit: Option<Expr>, offset: Option<Expr>, ties: Vec<SortKey> },
    /// Locks the rows of tables, and leaves out those that it must skip.
    Lock { input: Box<Plan>, tables: Vec<LockedTable> },
    /// Only the first columns.
    Truncate { input: Box<Plan>, width: usize },
    /// `blanks` as in `Distinct`
    SetOperation { kind: SetKind, all: bool, blanks: Vec<usize>, left: Box<Plan>, right: Box<Plan> },
    /// A query of a WITH clause, which runs once if `cached`. Then it uses nothing around it, and walks
    /// through the plan leave it out, or enter it only once: with queries that use the one before them
    /// twice, there would be twice as much to do for each. `rows` are the expected ones.
    Cte { id: usize, plan: Arc<Plan>, cached: bool, rows: f64 },
    Recursive { id: usize, base: Box<Plan>, step: Box<Plan>, distinct: bool, blanks: Vec<usize> },
    /// The rows that the last step of a recursion has found.
    Working { id: usize },
    /// What RETURNING of a statement in the WITH clause gave.
    Changed { id: usize },
}

/// A plan that finds a row of a table by its key.
pub struct ByKey<'p> {
    pub key: &'p Expr,
    /// For the row with its key behind its columns
    pub filter: &'p Option<Expr>,
    pub exprs: &'p [Expr],
}

impl Plan {
    /// If the plan reads one row of a table and nothing else before it computes its results.
    pub fn by_key(&self) -> Option<ByKey<'_>> {
        let Plan::Project { input, exprs } = self else { return None };
        let Plan::Source { source, width } = &**input else { return None };
        let Source::Scan(scan) = &**source else { return None };
        let count = scan.table.columns.len();
        match &scan.access {
            Access::Keys(keys) if keys.len() == 1 && scan.offset == 0 && scan.key_slot == Some(count) && *width == count + 1 => {
                Some(ByKey { key: &keys[0], filter: &scan.filter, exprs })
            }
            _ => None,
        }
    }

    /// If the plan reads rows of a table in the order of their keys, and nothing else from the database.
    /// Then a row can be changed as soon as the plan has given it, as long as its key stays.
    pub fn is_in_key_order(&self) -> bool {
        self.in_key_order().is_some()
    }

    /// The table that such a plan reads, and its results.
    pub fn in_key_order(&self) -> Option<(&Scan, &[Expr])> {
        let Plan::Project { input, exprs } = self else { return None };
        let Plan::Source { source, .. } = &**input else { return None };
        let Source::Scan(scan) = &**source else { return None };
        let is_ordered = matches!(scan.access, Access::All | Access::KeyRange { .. }) && scan.order.is_none();
        let is_alone = is_ordered && !scan.in_place && scan.filter.iter().chain(exprs).all(|e| !e.has_subquery());
        is_alone.then_some((scan, exprs))
    }
}

/// A table whose rows a query locks.
#[derive(Debug, Clone)]
pub struct LockedTable {
    pub table: Arc<Table>,
    /// The slot with the key of the row.
    pub slot: usize,
    pub lock: RowLock,
    pub wait: LockWait,
}

/// By hand, because it calls itself and must not use up the stack.
impl Clone for Plan {
    fn clone(&self) -> Self {
        if stack::is_low() {
            return stack::grow(|| self.clone());
        }
        match self {
            Plan::Source { source, width } => Plan::Source { source: source.clone(), width: width.clone() },
            Plan::Values(a) => Plan::Values(a.clone()),
            Plan::Filter { input, condition } => Plan::Filter { input: input.clone(), condition: condition.clone() },
            Plan::Project { input, exprs } => Plan::Project { input: input.clone(), exprs: exprs.clone() },
            Plan::ProjectSet { input, calls } => Plan::ProjectSet { input: input.clone(), calls: calls.clone() },
            Plan::Aggregate(a) => Plan::Aggregate(a.clone()),
            Plan::Window { input, windows, calls } => Plan::Window { input: input.clone(), windows: windows.clone(), calls: calls.clone() },
            Plan::Sort { input, keys, limit } => Plan::Sort { input: input.clone(), keys: keys.clone(), limit: limit.clone() },
            Plan::Distinct(a, blanks) => Plan::Distinct(a.clone(), blanks.clone()),
            Plan::DistinctOn { input, keys } => Plan::DistinctOn { input: input.clone(), keys: keys.clone() },
            Plan::Limit { input, limit, offset, ties } => Plan::Limit { input: input.clone(), limit: limit.clone(), offset: offset.clone(), ties: ties.clone() },
            Plan::Truncate { input, width } => Plan::Truncate { input: input.clone(), width: width.clone() },
            Plan::Lock { input, tables } => Plan::Lock { input: input.clone(), tables: tables.clone() },
            Plan::SetOperation { kind, all, blanks, left, right } => Plan::SetOperation { blanks: blanks.clone(), kind: kind.clone(), all: all.clone(), left: left.clone(), right: right.clone() },
            Plan::Cte { id, plan, cached, rows } => Plan::Cte { id: id.clone(), plan: plan.clone(), cached: cached.clone(), rows: rows.clone() },
            Plan::Recursive { id, base, step, distinct, blanks } => Plan::Recursive { blanks: blanks.clone(), id: id.clone(), base: base.clone(), step: step.clone(), distinct: distinct.clone() },
            Plan::Working { id } => Plan::Working { id: *id },
            Plan::Changed { id } => Plan::Changed { id: *id },
        }
    }
}

impl Plan {
    pub fn exprs<'e>(&'e self, f: &mut dyn FnMut(&'e Expr, usize)) {
        if stack::is_low() {
            return stack::grow(|| self.exprs(f));
        }
        let sort_keys = |keys: &'e [SortKey], f: &mut dyn FnMut(&'e Expr, usize)| keys.iter().for_each(|k| f(&k.expr, 0));
        match self {
            Plan::Source { source, .. } => source.exprs(f),
            Plan::Values(rows) => rows.iter().flatten().for_each(|e| f(e, 0)),
            Plan::Filter { input, condition } => {
                input.exprs(f);
                f(condition, 0);
            }
            Plan::Project { input, exprs } | Plan::DistinctOn { input, keys: exprs } => {
                input.exprs(f);
                exprs.iter().for_each(|e| f(e, 0));
            }
            Plan::ProjectSet { input, calls } => {
                input.exprs(f);
                calls.iter().flat_map(|c| &c.args).for_each(|e| f(e, 0));
            }
            Plan::Aggregate(a) => {
                a.input.exprs(f);
                a.keys.iter().for_each(|e| f(e, 0));
                for call in &a.calls {
                    call.args.iter().chain(&call.filter).for_each(|e| f(e, 0));
                    sort_keys(&call.order, f);
                }
            }
            Plan::Window { input, windows, calls } => {
                input.exprs(f);
                for w in windows {
                    w.partition.iter().for_each(|e| f(e, 0));
                    sort_keys(&w.order, f);
                    w.limits.iter().flatten().for_each(|e| f(e, 0));
                    for bound in [&w.frame.start, &w.frame.end] {
                        if let Bound::Preceding(e) | Bound::Following(e) = bound {
                            f(e, 0);
                        }
                    }
                }
                calls.iter().flat_map(|c| c.args.iter().chain(&c.filter)).for_each(|e| f(e, 0));
            }
            Plan::Sort { input, keys, limit } => {
                input.exprs(f);
                sort_keys(keys, f);
                limit.iter().for_each(|e| f(e, 0));
            }
            Plan::Limit { input, limit, offset, ties } => {
                input.exprs(f);
                limit.iter().chain(offset).for_each(|e| f(e, 0));
                sort_keys(ties, f);
            }
            Plan::Distinct(input, _) | Plan::Truncate { input, .. } | Plan::Lock { input, .. } => input.exprs(f),
            Plan::SetOperation { left, right, .. } | Plan::Recursive { base: left, step: right, .. } => {
                left.exprs(f);
                right.exprs(f);
            }
            Plan::Cte { plan, cached: false, .. } => plan.exprs(f),
            Plan::Cte { .. } | Plan::Working { .. } | Plan::Changed { .. } => {}
        }
    }

    pub fn exprs_mut(&mut self, f: &mut dyn FnMut(&mut Expr, usize)) {
        if stack::is_low() {
            return stack::grow(|| self.exprs_mut(f));
        }
        fn sort_keys(keys: &mut [SortKey], f: &mut dyn FnMut(&mut Expr, usize)) {
            keys.iter_mut().for_each(|k| f(&mut k.expr, 0));
        }
        match self {
            Plan::Source { source, .. } => source.exprs_mut(f),
            Plan::Values(rows) => rows.iter_mut().flatten().for_each(|e| f(e, 0)),
            Plan::Filter { input, condition } => {
                input.exprs_mut(f);
                f(condition, 0);
            }
            Plan::Project { input, exprs } | Plan::DistinctOn { input, keys: exprs } => {
                input.exprs_mut(f);
                exprs.iter_mut().for_each(|e| f(e, 0));
            }
            Plan::ProjectSet { input, calls } => {
                input.exprs_mut(f);
                calls.iter_mut().flat_map(|c| &mut c.args).for_each(|e| f(e, 0));
            }
            Plan::Aggregate(a) => {
                a.input.exprs_mut(f);
                a.keys.iter_mut().for_each(|e| f(e, 0));
                for call in &mut a.calls {
                    call.args.iter_mut().chain(&mut call.filter).for_each(|e| f(e, 0));
                    sort_keys(&mut call.order, f);
                }
            }
            Plan::Window { input, windows, calls } => {
                input.exprs_mut(f);
                for w in windows {
                    w.partition.iter_mut().for_each(|e| f(e, 0));
                    sort_keys(&mut w.order, f);
                    w.limits.iter_mut().flatten().for_each(|e| f(e, 0));
                    for bound in [&mut w.frame.start, &mut w.frame.end] {
                        if let Bound::Preceding(e) | Bound::Following(e) = bound {
                            f(e, 0);
                        }
                    }
                }
                calls.iter_mut().flat_map(|c| c.args.iter_mut().chain(&mut c.filter)).for_each(|e| f(e, 0));
            }
            Plan::Sort { input, keys, limit } => {
                input.exprs_mut(f);
                sort_keys(keys, f);
                limit.iter_mut().for_each(|e| f(e, 0));
            }
            Plan::Limit { input, limit, offset, ties } => {
                input.exprs_mut(f);
                limit.iter_mut().chain(offset).for_each(|e| f(e, 0));
                sort_keys(ties, f);
            }
            Plan::Distinct(input, _) | Plan::Truncate { input, .. } | Plan::Lock { input, .. } => input.exprs_mut(f),
            Plan::SetOperation { left, right, .. } | Plan::Recursive { base: left, step: right, .. } => {
                left.exprs_mut(f);
                right.exprs_mut(f);
            }
            Plan::Cte { plan, cached: false, .. } => Arc::make_mut(plan).exprs_mut(f),
            Plan::Cte { .. } | Plan::Working { .. } | Plan::Changed { .. } => {}
        }
    }

    /// Calls `f` for the plans directly inside this one, but not for those of subqueries.
    pub fn children_mut(&mut self, f: &mut dyn FnMut(&mut Plan)) {
        fn in_source(source: &mut Source, f: &mut dyn FnMut(&mut Plan)) {
            if stack::is_low() {
                return stack::grow(|| in_source(source, f));
            }
            match source {
                Source::Query { plan, .. } => f(plan),
                Source::Join(join) => {
                    in_source(&mut join.left, f);
                    in_source(&mut join.right, f);
                }
                Source::Lookup { source, .. } | Source::Filter { source, .. } => in_source(source, f),
                _ => {}
            }
        }
        match self {
            Plan::Source { source, .. } => in_source(source, f),
            Plan::Values(_) | Plan::Working { .. } | Plan::Changed { .. } => {}
            Plan::Filter { input, .. }
            | Plan::Project { input, .. }
            | Plan::ProjectSet { input, .. }
            | Plan::Window { input, .. }
            | Plan::Sort { input, .. }
            | Plan::DistinctOn { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Truncate { input, .. }
            | Plan::Lock { input, .. }
            | Plan::Distinct(input, _) => f(input),
            Plan::Aggregate(a) => f(&mut a.input),
            Plan::SetOperation { left, right, .. } | Plan::Recursive { base: left, step: right, .. } => {
                f(left);
                f(right);
            }
            Plan::Cte { plan, cached: false, .. } => f(Arc::make_mut(plan)),
            Plan::Cte { .. } => {}
        }
    }

    /// Calls `f` for the subqueries of this plan and of those inside it, but not for those in subqueries.
    pub fn subqueries_mut(&mut self, f: &mut dyn FnMut(&mut Subquery)) {
        self.exprs_mut(&mut |e, _| e.each_subquery_mut(f));
    }

    /// Calls `f` for the expressions of this plan, but not for those of the plans inside it.
    pub fn own_exprs_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        // The plans inside are taken out for a moment.
        let mut inside = vec![];
        self.children_mut(&mut |child| inside.push(std::mem::replace(child, Plan::Values(vec![]))));
        self.exprs_mut(&mut |e, _| f(e));
        let mut inside = inside.into_iter();
        self.children_mut(&mut |child| {
            if let Some(plan) = inside.next() {
                *child = plan;
            }
        });
    }

    /// The same plan for a place `by` rows further in.
    pub fn shift(&mut self, by: usize) {
        self.exprs_mut(&mut |e, start| {
            e.replace(&mut |e, depth| match e {
                Expr::Outer { level, index } if *level > start + depth => Some(Expr::Outer { level: level + by, index: *index }),
                _ => None,
            });
        });
    }

    /// Gives all recursions new numbers.
    pub fn renumber(&mut self, id: &mut dyn FnMut() -> usize) {
        fn walk(plan: &mut Plan, known: &mut Vec<(usize, usize)>, id: &mut dyn FnMut() -> usize) {
            if stack::is_low() {
                return stack::grow(|| walk(plan, known, id));
            }
            match plan {
                Plan::Recursive { id: own, .. } => {
                    let new = id();
                    known.push((*own, new));
                    *own = new;
                }
                Plan::Working { id: own } => {
                    if let Some((_, new)) = known.iter().find(|k| k.0 == *own) {
                        *own = *new;
                    }
                }
                _ => {}
            }
            plan.children_mut(&mut |child| walk(child, known, id));
        }
        fn visit(plan: &mut Plan, known: &mut Vec<(usize, usize)>, id: &mut dyn FnMut() -> usize) {
            walk(plan, known, id);
            plan.subqueries_mut(&mut |q| visit(&mut q.plan, known, id));
        }
        visit(self, &mut vec![], id);
    }

    /// Calls `f` for this plan and all inside it, also those of subqueries, until it returns true.
    ///
    /// It is called for each use of a query of a WITH clause that is kept, but only once for what is inside.
    pub fn any(&self, f: &mut dyn FnMut(&Plan) -> bool) -> bool {
        self.any_but(&mut HashSet::new(), f)
    }

    fn any_but(&self, seen: &mut HashSet<usize>, f: &mut dyn FnMut(&Plan) -> bool) -> bool {
        // The expressions of all plans inside this one are visited here, so every subquery is entered once.
        // Entering them at every level would double the work with every level.
        let mut found = self.any_outside_subqueries(seen, f);
        self.exprs(&mut |e, _| {
            if !found {
                e.each_subquery(&mut |q| found = found || q.plan.any_but(seen, f));
            }
        });
        found
    }

    fn any_outside_subqueries(&self, seen: &mut HashSet<usize>, f: &mut dyn FnMut(&Plan) -> bool) -> bool {
        if stack::is_low() {
            return stack::grow(|| self.any_outside_subqueries(seen, f));
        }
        fn in_source(source: &Source, seen: &mut HashSet<usize>, f: &mut dyn FnMut(&Plan) -> bool) -> bool {
            if stack::is_low() {
                return stack::grow(|| in_source(source, seen, f));
            }
            match source {
                Source::Query { plan, .. } => plan.any_outside_subqueries(seen, f),
                Source::Join(join) => in_source(&join.left, seen, f) || in_source(&join.right, seen, f),
                Source::Lookup { source, .. } | Source::Filter { source, .. } => in_source(source, seen, f),
                _ => false,
            }
        }
        if f(self) {
            return true;
        }
        match self {
            Plan::Source { source, .. } => in_source(source, seen, f),
            Plan::Values(_) | Plan::Working { .. } | Plan::Changed { .. } => false,
            Plan::Filter { input, .. }
            | Plan::Project { input, .. }
            | Plan::ProjectSet { input, .. }
            | Plan::Window { input, .. }
            | Plan::Sort { input, .. }
            | Plan::DistinctOn { input, .. }
            | Plan::Limit { input, .. }
            | Plan::Truncate { input, .. }
            | Plan::Lock { input, .. }
            | Plan::Distinct(input, _) => input.any_outside_subqueries(seen, f),
            Plan::Aggregate(a) => a.input.any_outside_subqueries(seen, f),
            Plan::SetOperation { left, right, .. } | Plan::Recursive { base: left, step: right, .. } => {
                left.any_outside_subqueries(seen, f) || right.any_outside_subqueries(seen, f)
            }
            Plan::Cte { plan, cached: false, .. } => plan.any_outside_subqueries(seen, f),
            Plan::Cte { id, plan, .. } => seen.insert(*id) && plan.any_but(seen, f),
        }
    }

    /// The columns of rows around this plan, seen from the row in which the plan stands (level 0).
    pub fn outer_columns(&self) -> Vec<(usize, usize)> {
        let mut found = vec![];
        self.exprs(&mut |e, depth| {
            e.outer_columns(&mut |level, index| {
                if level > depth && !found.contains(&(level - depth - 1, index)) {
                    found.push((level - depth - 1, index));
                }
            });
        });
        found
    }

    pub fn is_volatile(&self) -> bool {
        let mut found = false;
        self.exprs(&mut |e, _| found = found || e.is_volatile());
        found || self.has_volatile_step()
    }

    /// If something is volatile that is in no expression of [`Self::exprs`].
    fn has_volatile_step(&self) -> bool {
        self.any(&mut |p| match p {
            Plan::ProjectSet { calls, .. } => calls.iter().any(|c| c.function.0.volatility == Volatility::Volatile),
            Plan::Cte { plan, cached: true, .. } => {
                let mut found = false;
                plan.exprs(&mut |e, _| found = found || e.any(&mut |e, _| e.is_volatile_call()));
                found
            }
            _ => false,
        })
    }

    /// If the plan reads the rows of a recursion that is outside of it, which change.
    pub fn uses_working_rows(&self) -> bool {
        let mut own = vec![];
        self.any(&mut |p| {
            if let Plan::Recursive { id, .. } = p {
                own.push(*id);
            }
            false
        });
        self.any(&mut |p| matches!(p, Plan::Working { id } if !own.contains(id)))
    }
}

impl FunctionRef {
    pub fn is_set(self) -> bool {
        matches!(self.0.kind, Kind::Set { .. })
    }
}
