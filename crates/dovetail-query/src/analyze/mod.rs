//! Finds out what the names in a query mean and which types its expressions have, and makes a plan
//! of it. After that a query cannot fail because of its form, only because of its data.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use dovetail_common::stack;
use dovetail_common::{DovetailError, Result, SqlType, Value};
use dovetail_sql::{At, Expr as Ast, JoinClause, JoinType, Literal, LockWait, MergeAction, SelectItem, SelectStmt, SetOpKind, Statement, TableAlias, TableFactor, ONE_COLUMN};

use crate::cast::{cast_kind, common_type, CastKind};
use crate::eval::{Database, Env};
use crate::func::{self, Kind};
use crate::plan::*;
use write::{Change, Main, Work};

mod expr;
pub use expr::{output_name, symbol};
mod group;
mod json;
mod lock;
pub mod view;
pub mod write;

pub(crate) use expr::{Ctx, Found, Place};

/// An expression with its type. A quoted literal or a parameter may still have the type `unknown`.
#[derive(Debug, Clone, PartialEq)]
pub struct Typed {
    pub expr: Expr,
    pub ty: SqlType,
}

impl Typed {
    pub fn new(expr: Expr, ty: SqlType) -> Typed {
        Typed { expr, ty }
    }
}

/// A column that a query can use.
#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub value: Typed,
}

/// A table or subquery in a FROM clause.
#[derive(Debug, Clone)]
pub struct Rel {
    pub name: String,
    pub columns: Vec<Column>,
    /// The table with the slot of its first column.
    pub table: Option<(Arc<Table>, usize)>,
    /// The rows of a function are plain values if they have only one column.
    pub is_value: bool,
}

/// The names that an expression can use, and those of the queries around it.
#[derive(Clone, Default)]
pub struct Frame<'f> {
    pub rels: Vec<Rel>,
    /// The columns without the name of a table in front, which are also those of `*`.
    pub visible: Vec<Column>,
    /// The names cannot be used, but the frame counts as a level.
    pub hidden: bool,
    pub parent: Option<&'f Frame<'f>>,
}

/// A query with the names and types of its columns.
#[derive(Debug, Clone)]
pub struct Query {
    pub plan: Plan,
    pub columns: Vec<(String, SqlType)>,
}

/// A query of a WITH clause.
pub(crate) struct Cte {
    name: String,
    columns: Vec<(String, SqlType)>,
    /// `None` while the first part of a recursion must not use it.
    plan: Option<Plan>,
    /// How many frames are around it.
    depth: usize,
    used: Cell<bool>,
    /// A statement without RETURNING.
    is_silent: bool,
}

pub(crate) type Ctes = Vec<Rc<Cte>>;

struct Part {
    cte: Rc<Cte>,
    /// Which of the queries before it are used by it.
    needs: Vec<usize>,
    change: Option<(usize, Change)>,
}

/// What the names in the text of a query stand for, by their place in it. A name in a view that the query
/// uses is not here.
#[derive(Debug, Default)]
pub struct Notes {
    /// What `*` stands for: names of columns, with the name of their table if that is known.
    pub stars: BTreeMap<usize, Vec<(Option<String>, String)>>,
    /// Tables and views as they are written, and if they have another name in the query.
    pub relations: BTreeMap<usize, (String, bool)>,
    /// OIDs of tables and numbers of their columns.
    pub columns: BTreeMap<usize, (i64, usize)>,
    /// Those of the columns that give a column of a result its name.
    pub names: BTreeSet<usize>,
}

pub struct Analyzer<'a> {
    pub db: &'a dyn Database,
    /// The types of the parameters as far as they are known.
    params: RefCell<Vec<SqlType>>,
    next_id: Cell<usize>,
    views: RefCell<Vec<String>>,
    notes: Option<RefCell<Notes>>,
    /// If the next WITH clause is that of the statement itself and may change data.
    may_change: Cell<bool>,
    /// The queries of that WITH clause.
    parts: RefCell<Vec<Part>>,
    env: Env<'a>,
}

fn error<T>(code: &'static str, message: impl Into<String>) -> Result<T> {
    Err(DovetailError::sql(code, message))
}

impl<'f> Frame<'f> {
    fn depth(&self) -> usize {
        1 + self.parent.map_or(0, Frame::depth)
    }

    fn below(parent: Option<&'f Frame<'f>>) -> Frame<'f> {
        Frame { hidden: true, parent, ..Frame::default() }
    }
}

/// `tableoid`, which every table has without being part of `*`. In an outer join, a row without partner has
/// none, which a column that is never NULL shows. A table without such a column does not have it here.
fn table_oid(rel: &Rel, name: &str) -> Option<Column> {
    let (table, _) = rel.table.as_ref().filter(|_| name == "tableoid")?;
    let sure = rel.columns.get(table.columns.iter().position(|c| !c.nullable)?)?;
    let is_missing = Expr::IsNull { expr: Box::new(sure.value.expr.clone()), negated: false };
    let whens = vec![(is_missing, Expr::Const(Value::Null))];
    let expr = Expr::Case { whens, otherwise: Box::new(Expr::Const(Value::Int64(table.oid))) };
    Some(Column { name: name.to_owned(), value: Typed::new(expr, SqlType::Oid) })
}

fn one_of<'c>(columns: impl Iterator<Item = &'c Column>, name: &str) -> Result<Option<&'c Column>> {
    let mut found = columns.filter(|c| c.name == name);
    let first = found.next();
    if found.next().is_some() {
        return error("42702", format!("column reference \"{name}\" is ambiguous"));
    }
    Ok(first)
}

impl<'a> Analyzer<'a> {
    /// `params` may have fewer types than there are parameters, or `Unknown` for some.
    pub fn new(db: &'a dyn Database, params: Vec<SqlType>) -> Analyzer<'a> {
        Analyzer { db, params: RefCell::new(params), next_id: Cell::new(0), views: RefCell::default(), notes: None, may_change: Cell::new(false), parts: RefCell::default(), env: Env::new(db, &[]) }
    }

    /// Finds out what the names in a query stand for. `*` in its places is noted, too.
    pub fn notes(db: &'a dyn Database, stmt: &SelectStmt) -> Result<(Query, Notes)> {
        let mut analyzer = Analyzer::new(db, vec![]);
        analyzer.notes = Some(RefCell::default());
        let query = analyzer.select(stmt)?;
        Ok((query, analyzer.notes.take().map(RefCell::into_inner).unwrap_or_default()))
    }

    fn note(&self, at: At, note: impl FnOnce(&mut Notes, usize)) {
        if let (Some(notes), 0, true) = (&self.notes, self.views.borrow().len(), at.0 != usize::MAX) {
            note(&mut notes.borrow_mut(), at.0);
        }
    }

    fn note_column(&self, at: At, frame: &Frame, value: &Expr) {
        let Expr::Column(slot) = value else { return };
        let mut tables = frame.rels.iter().filter_map(|r| r.table.as_ref());
        if let Some((table, offset)) = tables.find(|(t, offset)| (*offset..offset + t.columns.len()).contains(slot)) {
            self.note(at, |notes, at| _ = notes.columns.insert(at, (table.oid, slot - offset)));
        }
    }


    /// The types of all parameters, once everything is analyzed.
    pub fn param_types(&self) -> Vec<SqlType> {
        self.params.borrow().iter().map(|t| if *t == SqlType::Unknown { SqlType::Text } else { t.clone() }).collect()
    }

    pub(crate) fn id(&self) -> usize {
        self.next_id.set(self.next_id.get() + 1);
        self.next_id.get()
    }

    /// Makes a plan for a complete query.
    pub fn select(&self, stmt: &SelectStmt) -> Result<Query> {
        self.may_change.set(false);
        self.whole_query(stmt)
    }

    fn whole_query(&self, stmt: &SelectStmt) -> Result<Query> {
        let mut query = self.query(stmt, None, &vec![])?;
        self.settle(&mut query)?;
        crate::optimize::finish(&mut query.plan);
        Ok(query)
    }

    /// Literals whose type nobody has decided are texts.
    fn settle(&self, query: &mut Query) -> Result<()> {
        for i in 0..query.columns.len() {
            if query.columns[i].1 == SqlType::Unknown {
                self.set_output(query, i, &SqlType::Text)?;
            }
        }
        Ok(())
    }

    /// Changes the type of a column of a query.
    fn set_output(&self, query: &mut Query, i: usize, to: &SqlType) -> Result<()> {
        let from = std::mem::replace(&mut query.columns[i].1, to.clone());
        if from == *to {
            return Ok(());
        }
        if from == SqlType::Unknown && self.set_unknown(&mut query.plan, i, to)? {
            return Ok(());
        }
        let columns = (0..query.columns.len()).map(|c| match c == i {
            true => self.convert(Typed::new(Expr::Column(c), if from == SqlType::Unknown { SqlType::Text } else { from.clone() }), to, true),
            false => Ok(Expr::Column(c)),
        });
        let exprs = columns.collect::<Result<_>>()?;
        let input = std::mem::replace(&mut query.plan, Plan::Values(vec![]));
        query.plan = Plan::Project { input: Box::new(input), exprs };
        Ok(())
    }

    /// Decides the type of literals and parameters where they are.
    fn set_unknown(&self, plan: &mut Plan, i: usize, to: &SqlType) -> Result<bool> {
        if stack::is_low() {
            return stack::grow(|| self.set_unknown(plan, i, to));
        }
        let set = |e: &mut Expr| -> Result<()> {
            let known = std::mem::replace(e, Expr::Const(Value::Null));
            *e = self.convert(Typed::new(known, SqlType::Unknown), to, false)?;
            Ok(())
        };
        match plan {
            Plan::Project { exprs, .. } => set(&mut exprs[i])?,
            Plan::Values(rows) => rows.iter_mut().try_for_each(|row| set(&mut row[i]))?,
            Plan::Limit { input, .. } | Plan::Sort { input, .. } | Plan::Distinct(input, _) | Plan::Truncate { input, .. } => {
                return self.set_unknown(input, i, to);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn query(&self, stmt: &SelectStmt, parent: Option<&Frame>, ctes: &Ctes) -> Result<Query> {
        if stack::is_low() {
            return stack::grow(|| self.query(stmt, parent, ctes));
        }
        let ctes = self.with(&stmt.ctes, parent, ctes)?;
        let bare = Frame::below(parent);
        if let Some(lock) = stmt.locks.first() {
            if !stmt.set_ops.is_empty() {
                return error("0A000", format!("{} is not allowed with UNION/INTERSECT/EXCEPT", lock.lock.sql()));
            }
            if !stmt.values.is_empty() {
                return error("0A000", format!("{} cannot be applied to VALUES", lock.lock.sql()));
            }
        }
        let mut query = if !stmt.values.is_empty() {
            self.values(&stmt.values, &bare, &ctes)?
        } else if stmt.set_ops.is_empty() {
            return self.core(stmt, parent, &ctes);
        } else {
            // ORDER BY and LIMIT belong to the combined rows.
            self.core(&SelectStmt { ctes: vec![], set_ops: vec![], order_by: vec![], limit: None, offset: None, ..stmt.clone() }, parent, &ctes)?
        };
        for op in &stmt.set_ops {
            let right = self.query(&op.right, parent, &ctes)?;
            query = self.combine(op.op, op.all, query, right)?;
        }
        self.combined(query, stmt, &bare, &ctes)
    }

    /// What follows the last part of a UNION: `ORDER BY` and `LIMIT`
    fn combined(&self, query: Query, stmt: &SelectStmt, bare: &Frame, ctes: &Ctes) -> Result<Query> {
        let mut keys = vec![];
        for item in &stmt.order_by {
            let found = match &item.expr {
                Ast::Literal(Literal::Int(n)) => Some(self.position(*n, query.columns.len(), "ORDER BY")?),
                Ast::Column { table: None, name, .. } => query.columns.iter().position(|c| c.0 == *name),
                _ => return error("0A000", "invalid UNION/INTERSECT/EXCEPT ORDER BY clause"),
            };
            let Some(at) = found else {
                let Ast::Column { name, .. } = &item.expr else { unreachable!() };
                return error("42703", format!("column \"{name}\" does not exist"));
            };
            check_sortable(&query.columns[at].1)?;
            keys.push(sort_key(self.sortable(Typed::new(Expr::Column(at), query.columns[at].1.clone()))?, item));
        }
        self.limited(query, keys, vec![], stmt, bare, ctes)
    }

    fn position(&self, n: i64, count: usize, what: &str) -> Result<usize> {
        match usize::try_from(n) {
            Ok(n) if (1..=count).contains(&n) => Ok(n - 1),
            _ => error("42P10", format!("{what} position {n} is not in select list")),
        }
    }

    /// Adds sorting, LIMIT and OFFSET.
    fn limited(&self, query: Query, keys: Vec<SortKey>, locks: Vec<LockedTable>, stmt: &SelectStmt, bare: &Frame, ctes: &Ctes) -> Result<Query> {
        let Query { mut plan, columns } = query;
        let number = |e: &Option<Ast>, what: &'static str| -> Result<Option<Expr>> {
            let Some(e) = e else { return Ok(None) };
            let mut ctx = Ctx::new(bare, ctes, Place::Limit(what));
            let typed = self.expr(e, &mut ctx)?;
            if !typed.ty.is_number() && typed.ty != SqlType::Unknown {
                return error("42804", format!("argument of {what} must be type bigint, not type {}", typed.ty));
            }
            self.convert(typed, &SqlType::Int8, false).map(Some)
        };
        let (limit, offset) = (number(&stmt.limit, "LIMIT")?, number(&stmt.offset, "OFFSET")?);
        if !keys.is_empty() {
            let top = match &limit {
                Some(limit) if !stmt.with_ties && locks.is_empty() => std::iter::once(limit).chain(&offset).cloned().collect(),
                _ => vec![],
            };
            // Later keys mean nothing if the first one is different in every row.
            if !plan.read_in_order(&keys[0].expr, keys[0].descending, keys.len() == 1) {
                plan = Plan::Sort { input: Box::new(plan), keys: keys.clone(), limit: top };
            }
        } else if stmt.with_ties {
            return error("42601", "WITH TIES cannot be specified without ORDER BY clause");
        }
        if !locks.is_empty() {
            if stmt.with_ties && locks.iter().any(|l| l.wait == LockWait::SkipLocked) {
                return error("42601", "SKIP LOCKED and WITH TIES options cannot be used together");
            }
            plan = Plan::Lock { input: Box::new(plan), tables: locks };
        }
        if limit.is_some() || offset.is_some() {
            let ties = if stmt.with_ties { keys } else { vec![] };
            plan = Plan::Limit { input: Box::new(plan), limit, offset, ties };
        }
        Ok(Query { plan, columns })
    }

    fn values(&self, rows: &[Vec<Ast>], bare: &Frame, ctes: &Ctes) -> Result<Query> {
        let mut typed = vec![];
        for row in rows {
            if row.len() != rows[0].len() {
                return error("42601", "VALUES lists must all be the same length");
            }
            let mut ctx = Ctx::new(bare, ctes, Place::Clause("VALUES"));
            typed.push(row.iter().map(|e| self.expr(e, &mut ctx)).collect::<Result<Vec<_>>>()?);
        }
        let mut types = vec![];
        for i in 0..rows[0].len() {
            let all: Vec<&SqlType> = typed.iter().map(|row: &Vec<Typed>| &row[i].ty).collect();
            types.push(match all.iter().all(|t| **t == SqlType::Unknown) {
                true => SqlType::Unknown,
                false => common_type(all, "VALUES")?,
            });
        }
        let convert = |row: Vec<Typed>| {
            let exprs = row.into_iter().zip(&types).map(|(e, ty)| if *ty == SqlType::Unknown { Ok(e.expr) } else { self.convert(e, ty, false) });
            exprs.collect::<Result<Vec<_>>>()
        };
        let plan = Plan::Values(typed.into_iter().map(convert).collect::<Result<_>>()?);
        let columns = types.into_iter().enumerate().map(|(i, ty)| (format!("column{}", i + 1), ty)).collect();
        Ok(Query { plan, columns })
    }

    fn combine(&self, op: SetOpKind, all: bool, mut left: Query, mut right: Query) -> Result<Query> {
        let (kind, name) = match op {
            SetOpKind::Union => (SetKind::Union, "UNION"),
            SetOpKind::Intersect => (SetKind::Intersect, "INTERSECT"),
            SetOpKind::Except => (SetKind::Except, "EXCEPT"),
        };
        if left.columns.len() != right.columns.len() {
            return error("42601", format!("each {name} query must have the same number of columns"));
        }
        let mut blanks = vec![];
        for i in 0..left.columns.len() {
            let ty = common_type([&left.columns[i].1, &right.columns[i].1], name)?;
            if !all {
                check_groupable(&ty)?;
            }
            self.set_output(&mut left, i, &ty)?;
            self.set_output(&mut right, i, &ty)?;
            if ty == SqlType::Char(None) {
                blanks.push(i);
            }
        }
        let plan = Plan::SetOperation { kind, all, blanks, left: Box::new(left.plan), right: Box::new(right.plan) };
        Ok(Query { plan, columns: left.columns })
    }

    // -----------------------------------------------------------------------------------------
    // WITH
    // -----------------------------------------------------------------------------------------

    /// Adds the queries of a WITH clause.
    fn with(&self, defs: &[dovetail_sql::CteDef], parent: Option<&Frame>, ctes: &Ctes) -> Result<Ctes> {
        if stack::is_low() {
            return stack::grow(|| self.with(defs, parent, ctes));
        }
        let may_change = self.may_change.replace(false);
        let mut ctes = ctes.clone();
        for def in defs {
            if def.change.is_some() && !may_change {
                return error("0A000", "WITH clause containing a data-modifying statement must be at the top level");
            }
            let mut change = None;
            let cte = Rc::new(self.cte(def, parent, &ctes, &mut change)?);
            ctes.push(cte.clone());
            if may_change {
                let mut parts = self.parts.borrow_mut();
                // Only what is used from here on counts.
                let needs = (0..parts.len()).filter(|i| parts[*i].cte.used.replace(false)).collect();
                parts.push(Part { cte, needs, change });
            }
        }
        Ok(ctes)
    }

    /// The statements of the WITH clause in the order in which they must run: those whose rows the
    /// statement needs, and those that run after it. PostgreSQL starts the latter from the end.
    fn changes(&self) -> (Vec<(usize, Change)>, Vec<(usize, Change)>) {
        let mut parts = self.parts.take();
        let mut wanted: Vec<bool> = parts.iter().map(|p| p.cte.used.get()).collect();
        let mut take = |wanted: &mut Vec<bool>, out: &mut Vec<(usize, Change)>| {
            for i in (0..parts.len()).rev() {
                if wanted[i] {
                    parts[i].needs.iter().for_each(|n| wanted[*n] = true);
                }
            }
            out.extend(parts.iter_mut().zip(&*wanted).filter(|(_, wanted)| **wanted).filter_map(|(p, _)| p.change.take()));
        };
        let (mut first, mut last) = (vec![], vec![]);
        take(&mut wanted, &mut first);
        for i in (0..wanted.len()).rev() {
            wanted[i] = true;
            take(&mut wanted, &mut last);
        }
        (first, last)
    }

    /// The plan of a statement that reads or changes rows.
    pub fn statement(&self, stmt: &Statement) -> Result<Work> {
        self.may_change.set(true);
        let main = match stmt {
            Statement::Select(select) => Main::Select(self.whole_query(select)?),
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => Main::Change(self.change(stmt, &vec![])?),
            _ => return Err(DovetailError::unsupported("this statement here")),
        };
        let (first, last) = self.changes();
        Ok(Work { first, main, last })
    }

    fn change(&self, stmt: &Statement, ctes: &Ctes) -> Result<Change> {
        let (name, what) = match stmt {
            Statement::Insert(s) => (&s.table_name, "insert into"),
            Statement::Update(s) => (&s.table_name, "update"),
            Statement::Delete(s) => (&s.table_name, "delete from"),
            Statement::Merge(s) => (&s.table_name, "merge into"),
            _ => return Err(DovetailError::unsupported("this statement here")),
        };
        let (found, view) = self.written(name, what)?;
        let target = found.with(view.as_ref());
        if let Some(view) = &view {
            match stmt {
                Statement::Insert(_) | Statement::Update(_) => view.check_updatable(what)?,
                Statement::Merge(s) => {
                    for clause in &s.clauses {
                        match clause.action {
                            MergeAction::Insert { .. } => view.check_updatable("insert into")?,
                            MergeAction::Update(_) => view.check_updatable("update")?,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(match stmt {
            Statement::Insert(s) => Change::Insert(self.insert(s, target, ctes)?),
            Statement::Update(s) => Change::Update(self.update(s, target, ctes)?),
            Statement::Delete(s) => Change::Delete(self.delete(s, target, ctes)?),
            Statement::Merge(s) => Change::Merge(Box::new(self.merge(s, target, ctes)?)),
            _ => return Err(DovetailError::unsupported("this statement here")),
        })
    }

    fn cte(&self, def: &dovetail_sql::CteDef, parent: Option<&Frame>, ctes: &Ctes, change: &mut Option<(usize, Change)>) -> Result<Cte> {
        let depth = parent.map_or(0, Frame::depth);
        let rename = |query: &mut Query| -> Result<()> {
            if def.columns.len() > query.columns.len() {
                let message = format!("WITH query \"{}\" has {} columns available but {} columns specified", def.name, query.columns.len(), def.columns.len());
                return error("42P10", message);
            }
            query.columns.iter_mut().zip(&def.columns).for_each(|(c, name)| c.0.clone_from(name));
            Ok(())
        };
        let known = |plan: Option<Plan>, columns: &[(String, SqlType)]| {
            Rc::new(Cte { name: def.name.clone(), columns: columns.to_vec(), plan, depth, used: Cell::new(false), is_silent: false })
        };
        if let Some(stmt) = &def.change {
            let id = self.id();
            let mut ctes = ctes.clone();
            if def.recursive {
                // It must not use itself.
                ctes.push(known(None, &[]));
            }
            let made = self.change(stmt, &ctes)?;
            let mut query = Query { plan: Plan::Changed { id }, columns: made.returning().map_or(vec![], |r| r.columns.clone()) };
            let is_silent = made.returning().is_none();
            *change = Some((id, made));
            rename(&mut query)?;
            return Ok(Cte { name: def.name.clone(), columns: query.columns, plan: Some(query.plan), depth, used: Cell::new(false), is_silent });
        }
        let mut query = None;
        if def.recursive {
            let own = ctes.len();
            let mut ctes = ctes.clone();
            ctes.push(known(None, &[]));
            // The part behind the last UNION is repeated. Both parts are looked at once, whatever comes out:
            // with recursions inside each other, there would be several times as much to do for each.
            if let Some(last) = def.query.set_ops.last().filter(|op| op.op == SetOpKind::Union) {
                let mut ctes = self.with(&def.query.ctes, parent, &ctes)?;
                let mut base = def.query.clone();
                base.set_ops.pop();
                (base.ctes, base.order_by, base.limit, base.offset) = (vec![], vec![], None, None);
                let mut base = self.query(&base, parent, &ctes)?;
                let plain = base.clone();
                self.settle(&mut base)?;
                rename(&mut base)?;
                let id = self.id();
                let this = known(Some(Plan::Working { id }), &base.columns);
                ctes[own] = this.clone();
                let mut step = self.query(&last.right, parent, &ctes)?;
                if this.used.get() {
                    if !def.query.order_by.is_empty() || def.query.limit.is_some() || def.query.offset.is_some() {
                        return error("0A000", "ORDER BY, OFFSET and LIMIT in a recursive query are not implemented");
                    }
                    if step.columns.len() != base.columns.len() {
                        return error("42601", "each UNION query must have the same number of columns");
                    }
                    for i in 0..base.columns.len() {
                        let (have, want) = (step.columns[i].1.clone(), base.columns[i].1.clone());
                        let fits = have == SqlType::Unknown || common_type([&have, &want], "UNION")?.base() == want.base();
                        if !fits {
                            let message = format!(
                                "recursive query \"{}\" column {} has type {want} in non-recursive term but type {have} overall",
                                def.name,
                                i + 1
                            );
                            return error("42804", message);
                        }
                        self.set_output(&mut step, i, &want)?;
                    }
                    let blanks = blanks_in(&base.columns);
                    let plan = Plan::Recursive { blanks, id, base: Box::new(base.plan), step: Box::new(step.plan), distinct: !last.all };
                    query = Some(Query { plan, columns: base.columns });
                } else {
                    ctes[own] = known(None, &[]);
                    let all = self.combine(last.op, last.all, plain, step)?;
                    query = Some(self.combined(all, &def.query, &Frame::below(parent), &ctes)?);
                }
            } else {
                query = Some(self.query(&def.query, parent, &ctes)?);
            }
        }
        let mut query = match query {
            Some(query) => query,
            None => self.query(&def.query, parent, ctes)?,
        };
        self.settle(&mut query)?;
        rename(&mut query)?;
        let cached = query.plan.outer_columns().is_empty() && !query.plan.uses_working_rows();
        let plan = Plan::Cte { id: self.id(), rows: crate::optimize::estimate_plan(&query.plan), plan: Arc::new(query.plan), cached };
        Ok(Cte { name: def.name.clone(), columns: query.columns, plan: Some(plan), depth, used: Cell::new(false), is_silent: false })
    }

    // -----------------------------------------------------------------------------------------
    // FROM
    // -----------------------------------------------------------------------------------------

    pub(crate) fn from<'f>(
        &self,
        from: Option<&TableFactor>,
        joins: &[JoinClause],
        parent: Option<&'f Frame<'f>>,
        ctes: &Ctes,
        width: &mut usize,
    ) -> Result<(Source, Frame<'f>)> {
        let empty = Frame { parent, ..Frame::default() };
        let Some(from) = from else { return Ok((Source::Nothing, empty)) };
        self.joined(from, joins, empty, ctes, width)
    }

    /// `around` has the tables to the left, which LATERAL can use.
    fn joined<'f>(&self, from: &TableFactor, joins: &[JoinClause], around: Frame<'f>, ctes: &Ctes, width: &mut usize) -> Result<(Source, Frame<'f>)> {
        if stack::is_low() {
            return stack::grow(|| self.joined(from, joins, around, ctes, width));
        }
        let (mut source, mut frame) = self.factor(from, &around, ctes, width)?;
        for join in joins {
            let mut left = around.clone();
            left.rels.extend(frame.rels.iter().cloned());
            left.visible.extend(frame.visible.iter().cloned());
            let (right_source, right) = self.factor(&join.right, &left, ctes, width)?;
            if let Some(same) = right.rels.iter().find(|r| !r.name.is_empty() && frame.rels.iter().any(|l| l.name == r.name)) {
                return error("42712", format!("table name \"{}\" specified more than once", same.name));
            }
            let kind = match join.join_type {
                JoinType::Inner | JoinType::Cross => JoinKind::Inner,
                JoinType::Left => JoinKind::Left,
                JoinType::Right => JoinKind::Right,
                JoinType::Full => JoinKind::Full,
            };
            let common: Vec<String> = match join.natural {
                true => {
                    let names = frame.visible.iter().map(|c| &c.name);
                    names.filter(|n| right.visible.iter().any(|c| c.name == **n)).cloned().collect()
                }
                false => join.using_cols.clone(),
            };
            let mut on = vec![];
            let mut merged = vec![];
            for name in &common {
                let find = |columns: &[Column], side: &str| match one_of(columns.iter(), name) {
                    Ok(Some(c)) => Ok(c.value.clone()),
                    Ok(None) => error("42703", format!("column \"{name}\" specified in USING clause does not exist in {side} table")),
                    Err(_) => error("42702", format!("common column name \"{name}\" appears more than once in {side} table")),
                };
                let (l, r) = (find(&frame.visible, "left")?, find(&right.visible, "right")?);
                on.push(self.compare(CompareOp::Eq, l.clone(), r.clone())?.expr);
                let ty = common_type([&l.ty, &r.ty], "JOIN/USING")?;
                let (l, r) = (self.convert(l, &ty, false)?, self.convert(r, &ty, false)?);
                let expr = match kind {
                    JoinKind::Inner | JoinKind::Left => l,
                    JoinKind::Right => r,
                    JoinKind::Full => Expr::Coalesce(vec![l, r]),
                };
                merged.push(Column { name: name.clone(), value: Typed::new(expr, ty) });
            }
            frame.rels.extend(right.rels);
            let rest = std::mem::take(&mut frame.visible).into_iter().chain(right.visible).filter(|c| !common.contains(&c.name));
            frame.visible = merged.into_iter().chain(rest).collect();
            if let Some(condition) = &join.on {
                let mut ctx = Ctx::new(&frame, ctes, Place::Clause("JOIN conditions"));
                on.push(self.condition(condition, &mut ctx, "JOIN/ON")?);
            }
            source = Source::Join(Box::new(Join {
                kind,
                left: source,
                right: right_source,
                keys: vec![],
                on: Expr::all(on),
                left_slots: vec![],
                right_slots: vec![],
                few: None,
                dependent: false,
                id: None,
            }));
        }
        Ok((source, frame))
    }

    fn renamed(&self, name: &str, mut columns: Vec<Column>, alias: &TableAlias) -> Result<Vec<Column>> {
        if alias.columns.len() > columns.len() {
            let message = format!("table \"{name}\" has {} columns available but {} columns specified", columns.len(), alias.columns.len());
            return error("42P10", message);
        }
        columns.iter_mut().zip(&alias.columns).for_each(|(c, name)| c.name.clone_from(name));
        Ok(columns)
    }

    /// Columns in new slots.
    fn slots(columns: &[(String, SqlType)], width: &mut usize) -> (usize, Vec<Column>) {
        let offset = *width;
        *width += columns.len();
        let column = |(i, (name, ty)): (usize, &(String, SqlType))| Column { name: name.clone(), value: Typed::new(Expr::Column(offset + i), ty.clone()) };
        (offset, columns.iter().enumerate().map(column).collect())
    }

    fn factor<'f>(&self, factor: &TableFactor, around: &Frame<'f>, ctes: &Ctes, width: &mut usize) -> Result<(Source, Frame<'f>)> {
        let alias = factor.alias();
        let named = |source: Source, name: &str, columns: Vec<Column>, table: Option<(Arc<Table>, usize)>| -> Result<(Source, Frame<'f>)> {
            let columns = self.renamed(name, columns, alias)?;
            let is_value = matches!(source, Source::Functions { .. });
            let rel = Rel { name: name.to_owned(), columns: columns.clone(), table, is_value };
            Ok((source, Frame { rels: vec![rel], visible: columns, hidden: false, parent: around.parent }))
        };
        let of_query = |query: Query, name: &str, width: &mut usize| {
            let (offset, columns) = Self::slots(&query.columns, width);
            let source = Source::Query { plan: Box::new(query.plan), offset, width: columns.len(), filter: None, lateral: false };
            named(source, name, columns, None)
        };
        match factor {
            TableFactor::Nested { from, joins, alias } => {
                let (source, frame) = self.joined(from, joins, around.clone(), ctes, width)?;
                match &alias.name {
                    Some(name) => named(source, name, frame.visible, None),
                    None => Ok((source, frame)),
                }
            }
            TableFactor::Table { name, at, .. } => {
                let short = alias.name.as_deref().unwrap_or_else(|| name.rsplit('.').next().unwrap_or(name));
                if let Some(cte) = ctes.iter().rev().find(|c| c.name == *name) {
                    let Some(plan) = &cte.plan else {
                        let message = format!("recursive reference to query \"{name}\" must not appear within its non-recursive term");
                        return error("42P19", message);
                    };
                    if cte.is_silent {
                        return error("0A000", format!("WITH query \"{name}\" does not have a RETURNING clause"));
                    }
                    cte.used.set(true);
                    let mut plan = plan.clone();
                    let by = around.depth() - cte.depth;
                    if !matches!(plan, Plan::Cte { cached: true, .. } | Plan::Working { .. } | Plan::Changed { .. }) {
                        self.move_in(&mut plan, by);
                    }
                    return of_query(Query { plan, columns: cte.columns.clone() }, short, width);
                }
                self.note(*at, |notes, at| _ = notes.relations.insert(at, (name.clone(), alias.name.is_some())));
                match self.db.relation(name)? {
                    Some(Relation::Table(table)) => {
                        let all: Vec<_> = table.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
                        let (offset, columns) = Self::slots(&all, width);
                        named(Source::Scan(Box::new(Scan::new(table.clone(), offset))), short, columns, Some((table, offset)))
                    }
                    Some(Relation::View { columns, query, .. }) => {
                        let is_open = self.views.borrow().iter().any(|open| *open == name.to_string());
                        if is_open {
                            return error("42P17", format!("infinite recursion detected in rules for relation \"{name}\""));
                        }
                        self.views.borrow_mut().push(name.to_string());
                        let mut query = self.query(&query, None, &vec![])?;
                        self.views.borrow_mut().pop();
                        self.settle(&mut query)?;
                        query.columns.iter_mut().zip(columns).for_each(|(c, name)| c.0 = name);
                        of_query(query, short, width)
                    }
                    None if name.matches('.').count() > 1 => {
                        error("0A000", format!("cross-database references are not implemented: \"{name}\""))
                    }
                    None => error("42P01", format!("relation \"{name}\" does not exist")),
                }
            }
            TableFactor::Subquery { query, lateral, .. } => {
                let bare = Frame::below(around.parent);
                let parent = if *lateral { around } else { &bare };
                let mut query = self.query(query, Some(parent), ctes)?;
                self.settle(&mut query)?;
                if alias.name.as_deref() == Some(ONE_COLUMN) && query.columns.len() != 1 {
                    return error("42601", "subquery must return only one column");
                }
                of_query(query, alias.name.as_deref().unwrap_or(""), width)
            }
            TableFactor::Functions { calls, ordinality, column_types, .. } => {
                let mut ctx = Ctx::new(around, ctes, Place::Clause("functions in FROM"));
                let mut sets = vec![];
                for (name, args) in calls {
                    // `unnest(a, b)` stands for one call for each array.
                    let several = name == "unnest" && args.len() > 1;
                    let parts: Vec<&[Ast]> = if several { args.chunks(1).collect() } else { vec![&args[..]] };
                    for args in parts {
                        sets.push(self.set_call(name, args, alias, column_types, &mut ctx)?);
                    }
                }
                let mut all: Vec<(String, SqlType)> = sets.iter().flat_map(|s| s.columns.clone()).collect();
                // The name of the table is also that of the only column, unless it has a name of its own.
                if let ([(column, _)], [(function, _)], Some(name)) = (&mut all[..], &calls[..], &alias.name) {
                    if column == function {
                        column.clone_from(name);
                    }
                }
                if *ordinality {
                    all.push(("ordinality".into(), SqlType::Int8));
                }
                let (offset, columns) = Self::slots(&all, width);
                named(Source::Functions { calls: sets, ordinality: *ordinality, offset, filter: None }, factor.effective_name(), columns, None)
            }
        }
    }

    /// A function in a FROM clause.
    fn set_call(&self, name: &str, args: &[Ast], alias: &TableAlias, types: &[SqlType], ctx: &mut Ctx) -> Result<SetCall> {
        if name.starts_with("json") && name.contains("_populate_record") && (2..=3).contains(&args.len()) {
            return self.populate_call(name, args, ctx);
        }
        let args = args.iter().map(|e| self.expr(e, ctx)).collect::<Result<Vec<_>>>()?;
        let given: Vec<SqlType> = args.iter().map(|a| a.ty.clone()).collect();
        let resolved = func::resolve(name, &given)?;
        let mut columns = match &resolved.function.kind {
            Kind::Set { .. } => resolved.function.columns(&resolved),
            Kind::Scalar { .. } => vec![(name.to_owned(), resolved.ret.clone())],
            _ => return error("42803", format!("aggregate functions are not allowed in functions in FROM: {name}")),
        };
        if columns.is_empty() {
            if types.is_empty() {
                return error("42601", "a column definition list is required for functions returning \"record\"");
            }
            let types = types.iter().map(|ty| self.db.known_type(ty)).collect::<Result<Vec<_>>>()?;
            columns = alias.columns.iter().cloned().zip(types).collect();
        } else if !types.is_empty() {
            return error("42601", "a column definition list is only allowed for functions returning \"record\"");
        }
        let args = args.into_iter().zip(&resolved.args).map(|(a, ty)| self.convert(a, ty, false)).collect::<Result<_>>()?;
        Ok(SetCall { function: FunctionRef(resolved.function), args, types: resolved.args, ret: resolved.ret, columns })
    }

    /// `json_populate_record(NULL::t, json)` and its like: `json_to_record` with the columns of a table.
    fn populate_call(&self, name: &str, args: &[Ast], ctx: &mut Ctx) -> Result<SetCall> {
        let row = match &args[0] {
            // The row type of a table
            Ast::Cast { expr, ty: SqlType::Named(table) } if **expr == Ast::Literal(Literal::Null) => {
                self.db.relation(table)?.ok_or_else(|| DovetailError::sql("42704", format!("type \"{table}\" does not exist")))?
            }
            other => {
                let ty = self.expr(other, ctx)?.ty;
                if ty.is_record() {
                    return Err(DovetailError::unsupported(format!("{name} with a row that is not NULL")));
                }
                return error("42804", format!("first argument of {name} must be a row type"));
            }
        };
        let Relation::Table(table) = row else { return Err(DovetailError::unsupported(format!("{name} with a view"))) };
        let rest = args[1..].iter().map(|e| self.expr(e, ctx)).collect::<Result<Vec<_>>>()?;
        if rest.len() > 1 && (name.starts_with("jsonb") || !matches!(rest[1].ty, SqlType::Bool | SqlType::Unknown)) {
            return error("42883", format!("function {name} does not exist with these arguments"));
        }
        let resolved = func::resolve(&name.replace("populate", "to"), &[rest[0].ty.clone()])?;
        let columns = table.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
        let args = vec![self.convert(rest.into_iter().next().unwrap(), &resolved.args[0], false)?];
        Ok(SetCall { function: FunctionRef(resolved.function), args, types: resolved.args, ret: resolved.ret, columns })
    }

    /// Moves a plan of a WITH clause to a place `by` rows further in. Every copy of a recursion needs
    /// rows of its own.
    fn move_in(&self, plan: &mut Plan, by: usize) {
        plan.shift(by);
        plan.renumber(&mut || self.id());
    }

    // -----------------------------------------------------------------------------------------
    // SELECT
    // -----------------------------------------------------------------------------------------

    /// The columns of the select list, with `*` written out.
    pub(crate) fn projection(&self, items: &[SelectItem], ctx: &mut Ctx) -> Result<Vec<(String, Typed)>> {
        let mut out: Vec<(String, Typed)> = vec![];
        let frame = ctx.frame;
        for item in items {
            match item {
                SelectItem::Wildcard(at) => {
                    if frame.rels.is_empty() {
                        return error("42601", "SELECT * with no tables specified is not valid");
                    }
                    self.note(*at, |notes, at| {
                        let table = |c: &Column| {
                            let has = |r: &&Rel| r.columns.iter().any(|own| own.name == c.name && own.value.expr == c.value.expr);
                            frame.rels.iter().find(has).map(|r| r.name.clone()).filter(|n| !n.is_empty())
                        };
                        // What USING has merged is in no table alone.
                        let is_single = |c: &Column| frame.rels.iter().filter(|r| r.columns.iter().any(|own| own.name == c.name)).count() < 2;
                        let is_merged = |c: &Column| !is_single(c) && frame.visible.iter().filter(|v| v.name == c.name).count() == 1;
                        let all = frame.visible.iter().map(|c| (if is_merged(c) { None } else { table(c) }, c.name.clone()));
                        notes.stars.insert(at, all.collect());
                    });
                    out.extend(frame.visible.iter().map(|c| (c.name.clone(), c.value.clone())));
                }
                SelectItem::QualifiedWildcard(name, at) => {
                    let name = name.rsplit('.').next().unwrap_or(name);
                    let mut level = 0;
                    let mut next = Some(frame);
                    loop {
                        let Some(f) = next else {
                            return error("42P01", format!("missing FROM-clause entry for table \"{name}\""));
                        };
                        if let Some(rel) = f.rels.iter().find(|r| !f.hidden && r.name == name) {
                            let shifted = |c: &Column| (c.name.clone(), Typed::new(c.value.expr.clone().shifted(level), c.value.ty.clone()));
                            self.note(*at, |notes, at| {
                                let all = rel.columns.iter().map(|c| (Some(rel.name.clone()), c.name.clone()));
                                notes.stars.insert(at, all.collect());
                            });
                            out.extend(rel.columns.iter().map(shifted));
                            break;
                        }
                        level += 1;
                        next = f.parent;
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let typed = self.expr(expr, ctx)?;
                    if let (Ast::Column { at, .. }, None) = (expr, alias) {
                        self.note(*at, |notes, at| _ = notes.names.insert(at));
                    }
                    let name = alias.clone().unwrap_or_else(|| expr::output_name(expr).unwrap_or("?column?").to_owned());
                    out.push((name, typed));
                }
            }
        }
        Ok(out)
    }

    /// A SELECT without set operations.
    fn core(&self, stmt: &SelectStmt, parent: Option<&Frame>, ctes: &Ctes) -> Result<Query> {
        let mut width = 0;
        let handed_on = if stmt.locks.is_empty() { None } else { Some(self.handed_on(stmt, ctes)?) };
        let (from, joins) = handed_on.as_ref().map_or((&stmt.from, &stmt.joins), |(from, joins)| (from, joins));
        let (mut source, frame) = self.from(from.as_ref(), joins, parent, ctes, &mut width)?;
        let locks = match &handed_on {
            Some(from) => self.locked(stmt, from, &mut source, &frame, ctes, &mut width)?,
            None => vec![],
        };
        let mut conditions = vec![];
        if let Some(condition) = &stmt.where_clause {
            let mut ctx = Ctx::new(&frame, ctes, Place::Clause("WHERE"));
            self.condition(condition, &mut ctx, "WHERE")?.split(&mut conditions);
        }
        let mut ctx = Ctx::new(&frame, ctes, Place::Select);
        ctx.windows = &stmt.windows;
        let mut items = self.projection(&stmt.projection, &mut ctx)?;
        let count = items.len();

        // ORDER BY and DISTINCT ON can name a column of the result or use any expression, which then
        // becomes a hidden column.
        let place = |e: &Ast, what: &str, ctx: &mut Ctx, items: &mut Vec<(String, Typed)>| -> Result<usize> {
            if let Ast::Literal(Literal::Int(n)) = e {
                return self.position(*n, count, what);
            }
            if let Ast::Column { table: None, name, .. } = e {
                let mut same = (0..count).filter(|i| items[*i].0 == *name);
                if let Some(first) = same.next() {
                    if same.any(|other| items[other].1 != items[first].1) {
                        return error("42702", format!("{what} \"{name}\" is ambiguous"));
                    }
                    return Ok(first);
                }
            }
            if matches!(e, Ast::Literal(Literal::String(_) | Literal::Number(_))) {
                return error("42601", format!("non-integer constant in {what}"));
            }
            let mut typed = self.expr(e, ctx)?;
            if typed.ty == SqlType::Unknown {
                typed = Typed::new(self.convert(typed, &SqlType::Text, false)?, SqlType::Text);
            }
            Ok(items.iter().position(|i| i.1 == typed).unwrap_or_else(|| {
                items.push((String::new(), typed));
                items.len() - 1
            }))
        };
        let mut order = vec![];
        for item in &stmt.order_by {
            let at = place(&item.expr, "ORDER BY", &mut ctx, &mut items)?;
            check_sortable(&items[at].1.ty)?;
            order.push(sort_key(Expr::Column(at), item));
        }
        if stmt.distinct && items.len() > count {
            return error("42P10", "for SELECT DISTINCT, ORDER BY expressions must appear in select list");
        }
        let mut distinct_on: Vec<usize> = vec![];
        for e in &stmt.distinct_on {
            let at = place(e, "DISTINCT ON", &mut ctx, &mut items)?;
            if !distinct_on.contains(&at) {
                distinct_on.push(at);
            }
        }
        if !distinct_on.is_empty() {
            let mut ordered = order.iter().map(|k| if let Expr::Column(i) = k.expr { i } else { usize::MAX }).collect::<Vec<_>>();
            ordered.dedup();
            let leading = ordered.len().min(distinct_on.len());
            if ordered[..leading].iter().any(|i| !distinct_on.contains(i)) {
                return error("42P10", "SELECT DISTINCT ON expressions must match initial ORDER BY expressions");
            }
            for at in distinct_on.iter().filter(|at| !ordered.contains(at)) {
                order.push(SortKey { expr: Expr::Column(*at), descending: false, nulls_first: false });
            }
        }
        let sortable = |at: usize| self.sortable(Typed::new(Expr::Column(at), items[at].1.ty.clone()));
        for key in &mut order {
            if let Expr::Column(at) = key.expr {
                key.expr = sortable(at)?;
            }
        }
        let distinct_on = distinct_on.into_iter().map(sortable).collect::<Result<Vec<_>>>()?;

        let having = match &stmt.having {
            Some(having) => {
                ctx.place = Place::Having;
                Some(self.condition(having, &mut ctx, "HAVING")?)
            }
            None => None,
        };
        let mut found = ctx.found;
        if let Some(clause) = stmt.locks.first() {
            let is_grouped = !stmt.group_by.is_empty() || stmt.grouping_sets.is_some();
            let refused = [
                (stmt.distinct || !distinct_on.is_empty(), "DISTINCT clause"),
                (is_grouped, "GROUP BY clause"),
                (having.is_some(), "HAVING clause"),
                (!found.aggregates.is_empty(), "aggregate functions"),
                (!found.window_calls.is_empty(), "window functions"),
                (!found.sets.is_empty(), "set-returning functions in the target list"),
            ];
            if let Some((_, what)) = refused.iter().find(|r| r.0) {
                return error("0A000", format!("{} is not allowed with {what}", clause.lock.sql()));
            }
        }
        let mut exprs: Vec<Expr> = vec![];
        let mut columns = vec![];
        for (i, (name, typed)) in items.into_iter().enumerate() {
            exprs.push(typed.expr);
            if i < count {
                columns.push((name, typed.ty));
            }
        }
        let mut plan = self.optimized(source, conditions, width);
        let mut slots = width;
        if !stmt.group_by.is_empty() || stmt.grouping_sets.is_some() || having.is_some() || !found.aggregates.is_empty() || !found.groupings.is_empty() {
            let outputs: Vec<(&str, &Expr, &SqlType)> = columns.iter().zip(&exprs).map(|((name, ty), e)| (name.as_str(), e, ty)).collect();
            let grouping = self.grouping(stmt, &outputs, &frame, ctes)?;
            (plan, slots) = self.grouped(plan, grouping, &mut exprs, having, &mut found, &frame)?;
        }
        if !found.window_calls.is_empty() {
            let count = found.window_calls.len();
            plan = Plan::Window { input: Box::new(plan), windows: found.windows, calls: found.window_calls };
            let place = |e: &mut Expr| {
                e.replace(&mut |e, depth| match e {
                    Expr::WindowRef(i) => Some(Expr::at(depth, slots + i)),
                    _ => None,
                });
            };
            exprs.iter_mut().for_each(place);
            found.sets.iter_mut().flat_map(|s| &mut s.args).for_each(place);
            slots += count;
        }
        if !found.sets.is_empty() {
            plan = Plan::ProjectSet { input: Box::new(plan), calls: found.sets };
            exprs.iter_mut().for_each(|e| {
                e.replace(&mut |e, depth| match e {
                    Expr::SetRef(i) => Some(Expr::at(depth, slots + i)),
                    _ => None,
                });
            });
        }

        let bare = Frame::below(parent);
        // Values that are not needed for the order are computed only for the rows that are left.
        let is_costly = |e: &Expr| e.is_volatile() || e.has_subquery();
        let sort_first = !order.is_empty() && !stmt.distinct && distinct_on.is_empty() && stmt.limit.is_some() && exprs.iter().any(is_costly);
        if !locks.is_empty() || sort_first && !order.iter().any(|k| k.expr.any(&mut |e, _| matches!(e, Expr::Column(i) if is_costly(&exprs[*i])))) {
            for key in &mut order {
                key.expr.replace(&mut |e, depth| match e {
                    Expr::Column(i) if depth == 0 => Some(exprs[*i].clone()),
                    _ => None,
                });
            }
            exprs.truncate(count);
            let sorted = self.limited(Query { plan, columns }, order, locks, stmt, &bare, ctes)?;
            return Ok(Query { plan: Plan::Project { input: Box::new(sorted.plan), exprs }, columns: sorted.columns });
        }
        let hidden = exprs.len() > count;
        plan = Plan::Project { input: Box::new(plan), exprs };
        if stmt.distinct {
            columns.iter().try_for_each(|c| check_groupable(&c.1))?;
            plan = Plan::Distinct(Box::new(plan), blanks_in(&columns));
        }
        if !distinct_on.is_empty() {
            plan = Plan::Sort { input: Box::new(plan), keys: std::mem::take(&mut order), limit: vec![] };
            plan = Plan::DistinctOn { input: Box::new(plan), keys: distinct_on };
        }
        let mut query = self.limited(Query { plan, columns }, order, vec![], stmt, &bare, ctes)?;
        if hidden {
            query.plan = Plan::Truncate { input: Box::new(query.plan), width: count };
        }
        Ok(query)
    }
}

/// The columns whose values can be equal with another number of blanks at the end. With a fixed length all
/// have the same number.
fn blanks_in(columns: &[(String, SqlType)]) -> Vec<usize> {
    (0..columns.len()).filter(|i| columns[*i].1 == SqlType::Char(None)).collect()
}

fn sort_key(expr: Expr, item: &dovetail_sql::OrderByExpr) -> SortKey {
    SortKey { expr, descending: item.desc, nulls_first: item.nulls_first.unwrap_or(item.desc) }
}

/// If equal values of the type can be found, for DISTINCT and GROUP BY.
fn check_groupable(ty: &SqlType) -> Result<()> {
    match ty {
        SqlType::TsVector | SqlType::TsQuery => Ok(()),
        ty => check_sortable(ty),
    }
}

fn check_sortable(ty: &SqlType) -> Result<()> {
    match ty {
        SqlType::Json | SqlType::JsonPath => {
            error("42883", format!("could not identify an ordering operator for type {ty}"))
        }
        SqlType::TsVector | SqlType::TsQuery => Err(DovetailError::unsupported(format!("the order of values of type {ty}"))),
        _ => Ok(()),
    }
}

/// If a cast changes nothing, because all values of `from` are stored like those of `to`.
fn is_relabel(from: &SqlType, to: &SqlType) -> bool {
    use SqlType::*;
    match (from, to) {
        _ if from == to || from.base() == *to => true,
        (Text | Varchar(_) | Name | Json, Text | Varchar(None)) => true,
        (Int2, Int4 | Int8) | (Int4, Int8) | (Float4, Float8) => true,
        (f, Oid | Int8) if f.is_oid() => true,
        (Oid, t) if t.is_oid() => true,
        (Array(a) | Vector(a), Array(b)) => is_relabel(a, b),
        (InternalChar | NodeTree, Text | Varchar(None)) => true,
        (Xid, Int8) => true,
        (f, t) if f.is_record() && t.is_record() => true,
        _ => false,
    }
}

impl Analyzer<'_> {
    /// Converts an expression. The cast must be allowed, which only [`Self::cast`] checks.
    pub(crate) fn convert(&self, value: Typed, to: &SqlType, explicit: bool) -> Result<Expr> {
        let Typed { expr, ty } = value;
        let from = match (ty, &expr) {
            (SqlType::Unknown, Expr::Const(Value::Null)) => return Ok(expr),
            (SqlType::Unknown, Expr::Const(Value::Text(s))) => return Ok(Expr::Const(crate::cast::parse(s, to, explicit, self.db)?)),
            (SqlType::Unknown, Expr::Param(i)) => {
                let base = to.base();
                self.params.borrow_mut()[*i] = base.clone();
                base
            }
            (SqlType::Unknown, _) => SqlType::Text,
            (ty, _) => ty,
        };
        if is_relabel(&from, to) {
            return Ok(expr);
        }
        let is_plain = !from.is_oid() && !to.is_oid();
        Ok(self.fold(Expr::Cast { expr: Box::new(expr), from, to: to.clone(), explicit }, is_plain))
    }

    /// Evaluates an expression whose operands are constants, unless that fails.
    fn fold(&self, expr: Expr, is_immutable: bool) -> Expr {
        let mut constant = is_immutable;
        expr.children(&mut |e, _| constant = constant && matches!(e, Expr::Const(_)));
        if !constant {
            return expr;
        }
        let value = crate::eval::eval_owned(&expr, &crate::eval::Scope::EMPTY, &self.env);
        value.map_or(expr, Expr::Const)
    }

    /// A cast that is written in the query (`Explicit`), or that the place of the expression needs.
    pub fn cast(&self, value: Typed, to: &SqlType, kind: CastKind) -> Result<Expr> {
        match cast_kind(&value.ty, to) {
            Some(needed) if needed <= kind => self.convert(value, to, kind == CastKind::Explicit),
            _ => error("42846", format!("cannot cast type {} to {to}", value.ty)),
        }
    }

    /// A condition, which must be a truth value.
    pub(crate) fn condition(&self, e: &Ast, ctx: &mut Ctx, what: &str) -> Result<Expr> {
        let typed = self.expr(e, ctx)?;
        self.truth(typed, what)
    }

    fn truth(&self, typed: Typed, what: &str) -> Result<Expr> {
        match typed.ty {
            SqlType::Bool | SqlType::Unknown => self.convert(typed, &SqlType::Bool, false),
            ty => error("42804", format!("argument of {what} must be type boolean, not type {ty}")),
        }
    }
}
