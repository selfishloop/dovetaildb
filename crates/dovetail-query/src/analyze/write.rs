//! INSERT, UPDATE, DELETE and MERGE, and the expressions of constraints, defaults and partial indexes.
//!
//! The plan of a statement finds or makes the rows. The database then writes them.

use std::sync::Arc;

use dovetail_common::{Result, SqlType, Value};
use dovetail_sql::{Assignment, At, DeleteStmt, Expr as Ast, InsertSource, InsertStmt, OnConflictAction, OnConflictClause, SelectItem, SelectStmt, UpdateStmt};
use dovetail_sql::{JoinClause, MergeAction, MergeStmt, MergeWhen, TableAlias, TableFactor};

use super::expr::{Ctx, Place};
use super::view::{completed, View, ViewCheck};
use super::{error, Analyzer, Column, Ctes, Frame, Query, Rel, Typed};
use crate::cast::{cast_kind, CastKind};
use crate::optimize::json_path;
use crate::plan::{Expr, IndexKind, Join, JoinKind, Plan, Scan, Source, Table, EXPRESSION};

/// What the values of a column must follow.
#[derive(Debug, Clone, Default)]
pub struct ColumnRule {
    pub default: Option<Ast>,
    /// Computed from the other columns.
    pub generated: bool,
    /// `GENERATED ALWAYS AS IDENTITY`
    pub identity_always: bool,
}

/// A table to be written to.
#[derive(Clone, Copy)]
pub struct Target<'t> {
    pub table: &'t Arc<Table>,
    pub rules: &'t [ColumnRule],
    /// The name of the primary key, which has no index if it is the key of the rows in storage.
    pub primary_key: Option<&'t str>,
    /// If the statement names a view on the table.
    pub(crate) view: Option<&'t View>,
}

/// Expressions over the new row, the old row and then the columns of the other tables. The row that
/// does not exist has only NULLs.
#[derive(Debug, Clone)]
pub struct Returning {
    pub exprs: Vec<Expr>,
    pub columns: Vec<(String, SqlType)>,
}

/// What must not have a duplicate for the row to be inserted.
#[derive(Debug, Clone, PartialEq)]
pub enum Arbiter {
    /// The primary key, if it is the key of the rows in storage.
    Key,
    Index(usize),
}

#[derive(Debug, Clone)]
pub struct OnConflict {
    /// `None` for all.
    pub arbiters: Option<Vec<Arbiter>>,
    /// `None` to do nothing.
    pub update: Option<ConflictUpdate>,
}

/// Expressions over the row in the table and then the one that was to be inserted.
#[derive(Debug, Clone)]
pub struct ConflictUpdate {
    /// What the row that is there must meet to be seen through the view, before anything else.
    pub visible: Vec<ViewCheck>,
    pub columns: Vec<usize>,
    pub values: Vec<Expr>,
    pub filter: Option<Expr>,
}

#[derive(Debug, Clone)]
pub struct Insert {
    pub table: Arc<Table>,
    /// Gives a value for every column of the table, NULL for generated ones.
    pub plan: Plan,
    pub or_replace: bool,
    pub on_conflict: Option<OnConflict>,
    pub returning: Option<Returning>,
    pub checks: Vec<ViewCheck>,
    /// If the plan reads the table, once this is known.
    pub reads_target: std::sync::OnceLock<bool>,
}

#[derive(Debug, Clone)]
pub struct Update {
    pub table: Arc<Table>,
    /// Gives the key of a row, the new values of `columns` and those of the other tables.
    pub plan: Plan,
    pub columns: Vec<usize>,
    /// If all columns of the old row follow, because the plan [`Plan::is_in_key_order`].
    pub has_old: bool,
    pub returning: Option<Returning>,
    pub checks: Vec<ViewCheck>,
}

#[derive(Debug, Clone)]
pub struct Delete {
    pub table: Arc<Table>,
    /// Gives the key of a row and the values of the other tables.
    pub plan: Plan,
    pub returning: Option<Returning>,
}

/// What a row of the target or the source leads to.
#[derive(Debug, Clone)]
pub enum MergeStep {
    Nothing,
    /// The new values of the columns.
    Update(Vec<usize>, Vec<Expr>),
    Delete,
    /// Values for all columns.
    Insert(Vec<Expr>),
}

#[derive(Debug, Clone)]
pub struct MergeCase {
    pub when: MergeWhen,
    pub condition: Option<Expr>,
    pub step: MergeStep,
}

#[derive(Debug, Clone)]
pub struct Merge {
    pub table: Arc<Table>,
    /// Gives the row of the target with its key and then that of the source with TRUE behind it. All of
    /// one of the two is NULL if there is none. The expressions of the cases are over it.
    pub plan: Plan,
    pub cases: Vec<MergeCase>,
    /// Expressions over the row of the target that counts, the old row, that of the source, the new row
    /// and the name of the action.
    pub returning: Option<Returning>,
    pub checks: Vec<ViewCheck>,
}

/// A statement that changes rows.
#[derive(Debug, Clone)]
pub enum Change {
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    Merge(Box<Merge>),
}

impl Change {
    pub fn table(&self) -> &Arc<Table> {
        match self {
            Change::Insert(c) => &c.table,
            Change::Update(c) => &c.table,
            Change::Delete(c) => &c.table,
            Change::Merge(c) => &c.table,
        }
    }

    /// What finds the rows.
    pub fn plan(&self) -> &Plan {
        match self {
            Change::Insert(c) => &c.plan,
            Change::Update(c) => &c.plan,
            Change::Delete(c) => &c.plan,
            Change::Merge(c) => &c.plan,
        }
    }

    pub fn returning(&self) -> Option<&Returning> {
        match self {
            Change::Insert(c) => c.returning.as_ref(),
            Change::Update(c) => c.returning.as_ref(),
            Change::Delete(c) => c.returning.as_ref(),
            Change::Merge(c) => c.returning.as_ref(),
        }
    }

    /// What the new rows must meet because of the views that they are written through.
    pub fn checks(&self) -> &[ViewCheck] {
        match self {
            Change::Insert(c) => &c.checks,
            Change::Update(c) => &c.checks,
            Change::Delete(_) => &[],
            Change::Merge(c) => &c.checks,
        }
    }

    /// The expressions outside of the plan.
    pub fn exprs(&self) -> Vec<&Expr> {
        let mut all: Vec<&Expr> = self.returning().iter().flat_map(|r| &r.exprs).collect();
        all.extend(self.checks().iter().map(|c| &c.condition));
        match self {
            Change::Insert(c) => {
                let update = c.on_conflict.as_ref().and_then(|c| c.update.as_ref());
                all.extend(update.iter().flat_map(|u| u.visible.iter().map(|c| &c.condition).chain(&u.values).chain(&u.filter)));
            }
            Change::Merge(c) => {
                for case in &c.cases {
                    all.extend(&case.condition);
                    if let MergeStep::Update(_, values) | MergeStep::Insert(values) = &case.step {
                        all.extend(values);
                    }
                }
            }
            _ => {}
        }
        all
    }
}

#[derive(Debug, Clone)]
pub enum Main {
    Select(Query),
    Change(Change),
}

/// A statement with those of its WITH clause that change data. All of them see the tables as they were
/// before. The numbers are those of [`Plan::Changed`].
#[derive(Debug, Clone)]
pub struct Work {
    pub first: Vec<(usize, Change)>,
    pub main: Main,
    pub last: Vec<(usize, Change)>,
}

/// What the database knows about a table to be written to.
pub struct TargetTable {
    pub table: Arc<Table>,
    pub rules: Vec<ColumnRule>,
    pub primary_key: Option<String>,
}

/// The name of a table that only `merge_action()` can find.
pub(super) const MERGE_ACTION: &str = "merge_action()";

/// Completes expressions that stand outside of a plan.
pub(super) fn finished(exprs: Vec<Expr>) -> Vec<Expr> {
    let mut plan = Plan::Values(vec![exprs]);
    crate::optimize::finish(&mut plan);
    match plan {
        Plan::Values(mut rows) => rows.pop().unwrap_or_default(),
        _ => vec![],
    }
}

pub(super) fn rel_of(table: &Arc<Table>, name: &str, offset: usize) -> Rel {
    let column = |(i, c): (usize, &crate::plan::TableColumn)| Column { name: c.name.clone(), value: Typed::new(Expr::Column(offset + i), c.ty.clone()) };
    Rel { name: name.to_owned(), columns: table.columns.iter().enumerate().map(column).collect(), table: Some((table.clone(), offset)), is_value: false }
}

pub(super) fn frame_of(rels: Vec<Rel>) -> Frame<'static> {
    let visible = rels.iter().flat_map(|r| r.columns.iter().cloned()).collect();
    Frame { rels, visible, ..Frame::default() }
}

pub(super) fn short_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// The columns that an INSERT gives values for.
struct InsertInto<'t> {
    target: Target<'t>,
    /// Those of the table. Without names they are known when the values have been counted.
    columns: Vec<usize>,
    has_names: bool,
    overriding: bool,
}

impl<'t> InsertInto<'t> {
    fn new(target: Target<'t>, names: Option<&[String]>, overriding: bool) -> Result<InsertInto<'t>> {
        let mut into = InsertInto { target, columns: vec![], has_names: names.is_some(), overriding };
        if let Some(names) = names {
            into.columns = names.iter().map(|n| target.column(n)).collect::<Result<_>>()?;
            if let Some(i) = (1..names.len()).find(|i| names[..*i].contains(&names[*i])) {
                return error("42701", format!("column \"{}\" specified more than once", names[i]));
            }
            into.check_different()?;
        }
        Ok(into)
    }

    /// Decides which columns get this many values.
    fn count(&mut self, count: usize) -> Result<()> {
        let all = if self.has_names { self.columns.len() } else { self.target.width() };
        if count > all {
            return error("42601", "INSERT has more expressions than target columns");
        }
        if self.has_names && count < all {
            return error("42601", "INSERT has more target columns than expressions");
        }
        if !self.has_names {
            self.columns = (0..count).map(|i| self.target.base(i)).collect::<Result<_>>()?;
            self.check_different()?;
        }
        Ok(())
    }

    /// A view can have a column of the table several times.
    fn check_different(&self) -> Result<()> {
        match (1..self.columns.len()).find(|i| self.target.view.is_some() && self.columns[..*i].contains(&self.columns[*i])) {
            Some(i) => error("42601", format!("multiple assignments to same column \"{}\"", self.target.table.columns[self.columns[i]].name)),
            None => Ok(()),
        }
    }

    /// If the column may have a value other than DEFAULT.
    fn check(&self, column: usize) -> Result<()> {
        let (rule, name) = (&self.target.rules[column], &self.target.table.columns[column].name);
        if rule.generated || rule.identity_always && !self.overriding {
            return error("428C9", format!("cannot insert a non-DEFAULT value into column \"{name}\""));
        }
        Ok(())
    }
}

/// Moves the columns of a frame to other slots.
fn move_columns(frame: &mut Frame, to: impl Fn(usize) -> usize) {
    let columns = frame.rels.iter_mut().flat_map(|r| &mut r.columns).chain(&mut frame.visible);
    columns.for_each(|c| {
        c.value.expr.replace(&mut |e, depth| match e {
            Expr::Column(i) if depth == 0 => Some(Expr::Column(to(*i))),
            _ => None,
        });
    });
}

impl Analyzer<'_> {
    // -----------------------------------------------------------------------------------------
    // Expressions of the catalog
    // -----------------------------------------------------------------------------------------

    /// An expression over the columns of a table, in slots from 0. `what` is the name of the place, such
    /// as `check constraint`.
    pub fn over_table(&self, table: &Arc<Table>, e: &Ast, what: &'static str) -> Result<Typed> {
        let frame = frame_of(vec![rel_of(table, &table.name, 0)]);
        self.stored(&frame, e, what)
    }

    /// A condition over the columns of a table.
    pub fn check(&self, table: &Arc<Table>, e: &Ast, what: &'static str) -> Result<Expr> {
        let typed = self.over_table(table, e, what)?;
        self.truth(typed, what)
    }

    /// What an index holds instead of a column.
    pub fn index_expression(&self, table: &Arc<Table>, e: &Ast) -> Result<Typed> {
        let typed = self.over_table(table, e, "index expressions")?;
        match typed.ty {
            SqlType::Unknown => Ok(Typed::new(self.convert(typed, &SqlType::Text, false)?, SqlType::Text)),
            _ => Ok(typed),
        }
    }

    /// The value of a DEFAULT, for a column of type `ty`.
    pub fn default_value(&self, e: &Ast, column: &str, ty: &SqlType) -> Result<Expr> {
        let typed = self.stored(&Frame::default(), e, "DEFAULT expressions")?;
        self.assigned(typed, column, ty, "default expression")
    }

    /// An argument of `EXECUTE` for the parameter with this number.
    pub fn argument_value(&self, e: &Ast, number: usize, ty: &SqlType) -> Result<Expr> {
        let typed = self.stored(&Frame::default(), e, "EXECUTE parameters")?;
        match cast_kind(&typed.ty, ty) {
            Some(kind) if kind <= CastKind::Assignment => self.convert(typed, ty, false),
            _ => error("42804", format!("parameter ${number} of type {} cannot be coerced to the expected type {ty}", typed.ty)),
        }
    }

    /// The value of a generated column.
    pub fn generated_value(&self, table: &Arc<Table>, e: &Ast, column: usize) -> Result<Expr> {
        let typed = self.over_table(table, e, "column generation expressions")?;
        if !typed.expr.is_pure() {
            return error("42P17", "generation expression is not immutable");
        }
        let column = &table.columns[column];
        self.assigned(typed, &column.name, &column.ty, "generation expression")
    }

    fn stored(&self, frame: &Frame, e: &Ast, what: &'static str) -> Result<Typed> {
        let ctes = vec![];
        let mut ctx = Ctx::new(frame, &ctes, Place::Clause(what));
        let typed = self.expr(e, &mut ctx)?;
        if typed.expr.has_subquery() {
            return error("0A000", format!("cannot use subquery in {what}"));
        }
        // The statement that the value is for may have parameters of its own.
        if typed.expr.any(&mut |e, _| matches!(e, Expr::Param(_))) {
            return error("42P02", format!("there is no parameter in {what}"));
        }
        Ok(typed)
    }

    /// Converts a value to the type of the column that it is stored in.
    fn assigned(&self, value: Typed, column: &str, ty: &SqlType, what: &str) -> Result<Expr> {
        match cast_kind(&value.ty, ty) {
            Some(kind) if kind <= CastKind::Assignment => self.convert(value, ty, false),
            _ => error("42804", format!("column \"{column}\" is of type {} but {what} is of type {}", ty.base(), value.ty)),
        }
    }

    // -----------------------------------------------------------------------------------------
    // INSERT
    // -----------------------------------------------------------------------------------------

    pub(super) fn insert(&self, stmt: &InsertStmt, target: Target, ctes: &Ctes) -> Result<Insert> {
        let table = target.table;
        let mut into = InsertInto::new(target, stmt.columns.as_deref(), stmt.overriding)?;
        let ctes = self.with(&stmt.ctes, None, ctes)?;
        let bare = Frame::below(None);
        let mut plan = match &stmt.source {
            InsertSource::DefaultValues => {
                Plan::Values(vec![self.with_defaults(target, vec![None; table.columns.len()])?])
            }
            InsertSource::Values(rows) => {
                into.count(rows[0].len())?;
                let mut all = Vec::with_capacity(rows.len());
                for row in rows {
                    if row.len() != rows[0].len() {
                        return error("42601", "VALUES lists must all be the same length");
                    }
                    all.push(self.new_row(&into, row, &mut Ctx::new(&bare, &ctes, Place::Clause("VALUES")))?);
                }
                Plan::Values(all)
            }
            InsertSource::Query(select) => {
                let mut query = self.query(select, None, &ctes)?;
                into.count(query.columns.len())?;
                let mut values: Vec<Option<Expr>> = vec![None; table.columns.len()];
                for (i, column) in into.columns.iter().enumerate() {
                    into.check(*column)?;
                    let to = &table.columns[*column];
                    if query.columns[i].1 == SqlType::Unknown {
                        self.set_output(&mut query, i, &to.ty.base())?;
                    }
                    let value = Typed::new(Expr::Column(i), query.columns[i].1.clone());
                    values[*column] = Some(self.assigned(value, &to.name, &to.ty, "expression")?);
                }
                Plan::Project { input: Box::new(query.plan), exprs: self.with_defaults(target, values)? }
            }
        };
        crate::optimize::finish(&mut plan);
        let name = stmt.alias.as_deref().unwrap_or(short_name(&stmt.table_name));
        let on_conflict = stmt.on_conflict.as_ref().map(|c| self.on_conflict(c, target, name, &ctes)).transpose()?;
        let returning = self.returning(stmt.returning.as_deref(), target, name, Frame::default(), 0, false, &ctes)?;
        let checks = completed(target.checks());
        Ok(Insert { table: table.clone(), plan, or_replace: stmt.or_replace, on_conflict, returning, checks, reads_target: Default::default() })
    }

    /// Values for all columns from one row of VALUES.
    fn new_row(&self, into: &InsertInto, row: &[Ast], ctx: &mut Ctx) -> Result<Vec<Expr>> {
        let table = into.target.table;
        let mut values: Vec<Option<Expr>> = vec![None; table.columns.len()];
        for (e, column) in row.iter().zip(&into.columns) {
            if *e != Ast::Default {
                into.check(*column)?;
                values[*column] = Some(self.value_for(e, table, *column, ctx)?);
            }
        }
        self.with_defaults(into.target, values)
    }

    fn with_defaults(&self, target: Target, values: Vec<Option<Expr>>) -> Result<Vec<Expr>> {
        values.into_iter().enumerate().map(|(c, v)| v.map_or_else(|| self.default_of(target, c), Ok)).collect()
    }

    fn default_of(&self, target: Target, column: usize) -> Result<Expr> {
        let to = &target.table.columns[column];
        match &target.rules[column] {
            ColumnRule { default: Some(e), generated: false, .. } => self.default_value(e, &to.name, &to.ty),
            _ => Ok(Expr::Const(Value::Null)),
        }
    }

    fn value_for(&self, e: &Ast, table: &Table, column: usize, ctx: &mut Ctx) -> Result<Expr> {
        let to = &table.columns[column];
        // An empty array has no other hint of its type.
        if let (Ast::Array(items), Some(_)) = (e, to.ty.item()) {
            if items.is_empty() {
                return self.convert(self.expr(&Ast::Cast { expr: Box::new(e.clone()), ty: to.ty.clone() }, ctx)?, &to.ty, false);
            }
        }
        let typed = self.expr(e, ctx)?;
        self.assigned(typed, &to.name, &to.ty, "expression")
    }

    fn on_conflict(&self, clause: &OnConflictClause, target: Target, name: &str, ctes: &Ctes) -> Result<OnConflict> {
        let table = target.table;
        let key_is_storage = table.key.is_some_and(|k| table.primary_key == [k]);
        let arbiters = if let Some(constraint) = &clause.target_constraint {
            if target.view.is_some() {
                return error("42704", format!("constraint \"{constraint}\" for table \"{name}\" does not exist"));
            }
            if key_is_storage && target.primary_key == Some(constraint) {
                Some(vec![Arbiter::Key])
            } else {
                match table.indexes.iter().position(|i| (i.unique || i.is_deferrable) && i.predicate.is_none() && i.name == *constraint) {
                    Some(i) => Some(vec![Arbiter::Index(i)]),
                    None => return error("42704", format!("constraint \"{constraint}\" for table \"{}\" does not exist", table.name)),
                }
            }
        } else if clause.target_columns.is_empty() && clause.target_expressions.is_empty() {
            None
        } else {
            let own = frame_of(vec![target.rel(name, 0)]);
            let (mut wanted, mut paths) = (vec![], vec![]);
            for name in &clause.target_columns {
                match target.expression(name) {
                    Some(e) => paths.push(e),
                    None => wanted.push(target.column(name)?),
                }
            }
            for e in &clause.target_expressions {
                paths.push(self.stored(&own, e, "ON CONFLICT")?.expr);
            }
            for path in &paths {
                // One that no index has is a number that none has either.
                let at = table.expressions.iter().position(|(own, _)| own == path).unwrap_or(table.expressions.len());
                wanted.push(EXPRESSION + at);
            }
            wanted.sort_unstable();
            wanted.dedup();
            let mut given = vec![];
            if let Some(condition) = &clause.target_where {
                let typed = self.stored(&own, condition, "ON CONFLICT")?;
                self.truth(typed, "ON CONFLICT")?.split(&mut given);
            }
            let mut found = vec![];
            if key_is_storage && wanted == table.primary_key {
                found.push(Arbiter::Key);
            }
            for (i, index) in table.indexes.iter().enumerate() {
                let mut columns = index.columns.clone();
                columns.sort_unstable();
                let covered = index.condition.iter().all(|c| given.contains(c));
                let is_same = match &index.kind {
                    IndexKind::JsonPath(path) => {
                        matches!(&paths[..], [e] if wanted.len() == 1 && json_path(e, columns[0]).as_ref() == Some(path))
                    }
                    _ => columns == wanted,
                };
                if (index.unique || index.is_deferrable) && is_same && covered {
                    found.push(Arbiter::Index(i));
                }
            }
            if found.is_empty() {
                return error("42P10", "there is no unique or exclusion constraint matching the ON CONFLICT specification");
            }
            Some(found)
        };
        let OnConflictAction::DoUpdate { assignments, where_clause } = &clause.action else {
            return Ok(OnConflict { arbiters, update: None });
        };
        if arbiters.is_none() {
            return error("42601", "ON CONFLICT DO UPDATE requires inference specification or constraint name");
        }
        let width = table.columns.len();
        let frame = frame_of(vec![target.rel(name, 0), target.rel("excluded", width)]);
        let (columns, mut values) = self.assignments(assignments, target, &frame, ctes)?;
        if let Some(condition) = where_clause {
            let mut ctx = Ctx::new(&frame, ctes, Place::Clause("WHERE"));
            values.push(self.condition(condition, &mut ctx, "WHERE")?);
        }
        let mut values = finished(values);
        let filter = if where_clause.is_some() { values.pop() } else { None };
        Ok(OnConflict { arbiters, update: Some(ConflictUpdate { visible: completed(target.visible()), columns, values, filter }) })
    }

    // -----------------------------------------------------------------------------------------
    // UPDATE and DELETE
    // -----------------------------------------------------------------------------------------

    /// The columns that a SET clause changes, with their new values.
    fn assignments(&self, all: &[Assignment], target: Target, frame: &Frame, ctes: &Ctes) -> Result<(Vec<usize>, Vec<Expr>)> {
        let table = target.table;
        let (mut columns, mut values) = (vec![], vec![]);
        for assignment in all {
            let mut parts: Vec<Ast> = vec![];
            let count = assignment.columns.len();
            let mismatch = || error("42601", "number of columns does not match number of values");
            match &assignment.value {
                value if count == 1 => parts.push(match value {
                    // `(a) = ROW(1)`
                    Ast::Row(items) if items.len() == 1 => items[0].clone(),
                    other => other.clone(),
                }),
                Ast::Row(items) if items.len() == count => parts.extend(items.iter().cloned()),
                Ast::ScalarSubquery(query) => {
                    let names: Vec<String> = (0..count).map(|i| format!("c{i}")).collect();
                    for name in &names {
                        let alias = TableAlias { name: Some("row".into()), columns: names.clone() };
                        let from = Some(TableFactor::Subquery { query: query.clone(), alias, lateral: false });
                        let column = Ast::Column { table: Some("row".into()), name: name.clone(), at: At::NOWHERE };
                        let projection = vec![SelectItem::Expr { expr: column, alias: None }];
                        parts.push(Ast::ScalarSubquery(Box::new(SelectStmt { projection, from, ..SelectStmt::default() })));
                    }
                }
                Ast::Row(_) => return mismatch(),
                _ => return error("0A000", "source for a multiple-column UPDATE item must be a sub-SELECT or ROW() expression"),
            }
            for (name, value) in assignment.columns.iter().zip(&parts) {
                let column = target.column(name)?;
                if columns.contains(&column) {
                    return error("42601", format!("multiple assignments to same column \"{name}\""));
                }
                columns.push(column);
                let rule = &target.rules[column];
                if *value == Ast::Default && target.view.is_none() {
                    values.push(self.default_of(target, column)?);
                    continue;
                }
                if rule.generated || rule.identity_always {
                    return error("428C9", format!("column \"{name}\" can only be updated to DEFAULT"));
                }
                if *value == Ast::Default {
                    // The columns of a view have no defaults of their own.
                    values.push(Expr::Const(Value::Null));
                    continue;
                }
                let mut ctx = Ctx::new(frame, ctes, Place::Clause("UPDATE"));
                values.push(self.value_for(value, table, column, &mut ctx)?);
            }
        }
        // Generated columns follow the others.
        let mut at = 0;
        columns.retain(|c| {
            at += 1;
            let keep = !target.rules[*c].generated;
            if !keep {
                values.remove(at - 1);
                at -= 1;
            }
            keep
        });
        Ok((columns, values))
    }

    /// The table in slots from 0, the key of its rows and then the other tables.
    fn joined_target(&self, target: Target, name: &str, from: Option<&TableFactor>, joins: &[JoinClause], ctes: &Ctes) -> Result<(Source, Frame<'static>, Frame<'static>, usize)> {
        let table = target.table;
        let count = table.columns.len();
        let mut width = count + 1;
        let mut scan = Scan::new(table.clone(), 0);
        scan.key_slot = Some(count);
        let mut source = Source::Scan(Box::new(scan));
        let own = frame_of(vec![target.rel(name, 0)]);
        let mut others = Frame::default();
        if let Some(from) = from {
            let (right, frame) = self.joined(from, joins, Frame::default(), ctes, &mut width)?;
            if frame.rels.iter().any(|r| r.name == name) {
                return error("42712", format!("table name \"{name}\" specified more than once"));
            }
            others = frame;
            source = Source::Join(Box::new(Join {
                kind: JoinKind::Inner,
                left: source,
                right,
                keys: vec![],
                on: None,
                left_slots: vec![],
                right_slots: vec![],
                few: None,
                dependent: false,
                id: None,
            }));
        }
        let mut all = own;
        all.rels.extend(others.rels.iter().cloned());
        all.visible.extend(others.visible.iter().cloned());
        Ok((source, all, others, width))
    }

    pub(super) fn update(&self, stmt: &UpdateStmt, target: Target, ctes: &Ctes) -> Result<Update> {
        let table = target.table;
        let ctes = self.with(&stmt.ctes, None, ctes)?;
        let name = stmt.alias.as_deref().unwrap_or(short_name(&stmt.table_name));
        let (source, frame, others, width) = self.joined_target(target, name, stmt.from.as_ref(), &stmt.joins, &ctes)?;
        let (columns, values) = self.assignments(&stmt.assignments, target, &frame, &ctes)?;
        let mut conditions = target.filters();
        conditions.extend(self.conditions(stmt.where_clause.as_ref(), &frame, &ctes)?);
        let count = table.columns.len();
        let mut exprs = vec![Expr::Column(count)];
        exprs.extend(values);
        if stmt.returning.is_some() {
            exprs.extend((count + 1..width).map(Expr::Column));
        }
        let mut plan = Plan::Project { input: Box::new(self.optimized(source, conditions, width)), exprs };
        let has_old = plan.is_in_key_order();
        if let Plan::Project { exprs, .. } = &mut plan {
            exprs.extend((0..if has_old { count } else { 0 }).map(Expr::Column));
        }
        crate::optimize::finish(&mut plan);
        let returning = self.returning(stmt.returning.as_deref(), target, name, others, count + 1, false, &ctes)?;
        Ok(Update { table: table.clone(), plan, columns, has_old, returning, checks: completed(target.checks()) })
    }

    pub(super) fn delete(&self, stmt: &DeleteStmt, target: Target, ctes: &Ctes) -> Result<Delete> {
        let table = target.table;
        let ctes = self.with(&stmt.ctes, None, ctes)?;
        let name = stmt.alias.as_deref().unwrap_or(short_name(&stmt.table_name));
        let (source, frame, others, width) = self.joined_target(target, name, stmt.using.as_ref(), &stmt.joins, &ctes)?;
        let mut conditions = target.filters();
        conditions.extend(self.conditions(stmt.where_clause.as_ref(), &frame, &ctes)?);
        let count = table.columns.len();
        let mut exprs = vec![Expr::Column(count)];
        if stmt.returning.is_some() {
            exprs.extend((count + 1..width).map(Expr::Column));
        }
        let mut plan = Plan::Project { input: Box::new(self.optimized(source, conditions, width)), exprs };
        crate::optimize::finish(&mut plan);
        let returning = self.returning(stmt.returning.as_deref(), target, name, others, count + 1, true, &ctes)?;
        Ok(Delete { table: table.clone(), plan, returning })
    }

    fn conditions(&self, e: Option<&Ast>, frame: &Frame, ctes: &Ctes) -> Result<Vec<Expr>> {
        let mut conditions = vec![];
        if let Some(e) = e {
            let mut ctx = Ctx::new(frame, ctes, Place::Clause("WHERE"));
            self.condition(e, &mut ctx, "WHERE")?.split(&mut conditions);
        }
        Ok(conditions)
    }

    /// `others` has its columns in slots from `first`; behind the new and the old row they start at
    /// twice the number of columns.
    fn returning(&self, items: Option<&[SelectItem]>, target: Target, name: &str, mut others: Frame<'static>, first: usize, deleted: bool, ctes: &Ctes) -> Result<Option<Returning>> {
        let Some(items) = items else { return Ok(None) };
        let count = target.table.columns.len();
        move_columns(&mut others, |i| i - first + 2 * count);
        let mut frame = frame_of(vec![target.rel(name, if deleted { count } else { 0 })]);
        frame.rels.extend(others.rels);
        frame.visible.extend(others.visible);
        for (other, offset) in [("new", 0), ("old", count)] {
            if frame.rels.iter().all(|r| r.name != other) {
                frame.rels.push(target.rel(other, offset));
            }
        }
        self.returned(items, &frame, ctes).map(Some)
    }

    fn returned(&self, items: &[SelectItem], frame: &Frame, ctes: &Ctes) -> Result<Returning> {
        let mut ctx = Ctx::new(frame, ctes, Place::Clause("RETURNING"));
        let (mut exprs, mut columns) = (vec![], vec![]);
        for (name, typed) in self.projection(items, &mut ctx)? {
            let ty = if typed.ty == SqlType::Unknown { SqlType::Text } else { typed.ty.clone() };
            exprs.push(self.convert(typed, &ty, false)?);
            columns.push((name, ty));
        }
        Ok(Returning { exprs: finished(exprs), columns })
    }

    // -----------------------------------------------------------------------------------------
    // MERGE
    // -----------------------------------------------------------------------------------------

    pub(super) fn merge(&self, stmt: &MergeStmt, target: Target, ctes: &Ctes) -> Result<Merge> {
        let table = target.table;
        let ctes = self.with(&stmt.ctes, None, ctes)?;
        let name = stmt.alias.as_deref().unwrap_or(short_name(&stmt.table_name));
        for when in [MergeWhen::Matched, MergeWhen::NotMatchedByTarget, MergeWhen::NotMatchedBySource] {
            let mut same = stmt.clauses.iter().filter(|c| c.when == when).skip_while(|c| c.condition.is_some());
            if same.nth(1).is_some() {
                return error("42601", "unreachable WHEN clause specified after unconditional WHEN clause");
            }
        }
        let count = table.columns.len();
        let mut scan = Scan::new(table.clone(), 0);
        scan.key_slot = Some(count);
        let mut scan = Source::Scan(Box::new(scan));
        let filters = target.filters();
        if !filters.is_empty() {
            // What is not in the view is not there for the join either.
            let exprs = (0..=count).map(Expr::Column).collect();
            let plan = Plan::Project { input: Box::new(self.optimized(scan, filters, count + 1)), exprs };
            scan = Source::Query { plan: Box::new(plan), offset: 0, width: count + 1, filter: None, lateral: false };
        }
        let own = frame_of(vec![target.rel(name, 0)]);
        // The source gets a column that tells if there is a row.
        let mut width = 0;
        let (source, mut others) = self.joined(&stmt.source, &[], Frame::default(), &ctes, &mut width)?;
        if others.rels.iter().any(|r| r.name == name) {
            return error("42712", format!("name \"{name}\" specified more than once"));
        }
        let mut exprs: Vec<Expr> = (0..width).map(Expr::Column).collect();
        exprs.push(Expr::Const(Value::Bool(true)));
        let plan = Plan::Project { input: Box::new(self.optimized(source, vec![], width)), exprs };
        move_columns(&mut others, |i| i + count + 1);
        others.rels.iter_mut().for_each(|r| r.table = None);
        let mut both = own.clone();
        both.rels.extend(others.rels.iter().cloned());
        both.visible.extend(others.visible.iter().cloned());
        let on = self.condition(&stmt.on, &mut Ctx::new(&both, &ctes, Place::Clause("JOIN conditions")), "JOIN/ON")?;
        let has = |when| stmt.clauses.iter().any(|c| c.when == when);
        let all = count + 1 + width + 1;
        let source = Source::Join(Box::new(Join {
            kind: match (has(MergeWhen::NotMatchedBySource), has(MergeWhen::NotMatchedByTarget)) {
                (false, false) => JoinKind::Inner,
                (true, false) => JoinKind::Left,
                (false, true) => JoinKind::Right,
                (true, true) => JoinKind::Full,
            },
            left: scan,
            right: Source::Query { plan: Box::new(plan), offset: count + 1, width: width + 1, filter: None, lateral: false },
            keys: vec![],
            on: Some(on),
            left_slots: vec![],
            right_slots: vec![],
            few: None,
            dependent: false,
            id: None,
        }));
        let mut plan = Plan::Project { input: Box::new(self.optimized(source, vec![], all)), exprs: (0..all).map(Expr::Column).collect() };
        crate::optimize::finish(&mut plan);

        let mut cases = vec![];
        for clause in &stmt.clauses {
            let frame = match clause.when {
                MergeWhen::Matched => &both,
                MergeWhen::NotMatchedByTarget => &others,
                MergeWhen::NotMatchedBySource => &own,
            };
            let condition = match &clause.condition {
                Some(e) => finished(vec![self.condition(e, &mut Ctx::new(frame, &ctes, Place::Clause("MERGE WHEN conditions")), "WHEN")?]).pop(),
                None => None,
            };
            let step = match &clause.action {
                MergeAction::Nothing => MergeStep::Nothing,
                MergeAction::Delete => MergeStep::Delete,
                MergeAction::Update(assignments) => {
                    let (columns, values) = self.assignments(assignments, target, frame, &ctes)?;
                    MergeStep::Update(columns, finished(values))
                }
                MergeAction::Insert { columns, overriding, values } => {
                    let mut into = InsertInto::new(target, columns.as_deref(), *overriding)?;
                    values.iter().try_for_each(|row| into.count(row.len()))?;
                    let mut ctx = Ctx::new(frame, &ctes, Place::Clause("VALUES"));
                    MergeStep::Insert(finished(match values {
                        Some(row) => self.new_row(&into, row, &mut ctx)?,
                        None => self.with_defaults(target, vec![None; count])?,
                    }))
                }
            };
            cases.push(MergeCase { when: clause.when, condition, step });
        }
        let returning = match &stmt.returning {
            Some(items) => {
                let mut frame = others.clone();
                move_columns(&mut frame, |i| i - (count + 1) + 2 * count);
                let own = target.rel(name, 0);
                frame.visible.extend(own.columns.iter().cloned());
                frame.rels.push(own);
                for (other, offset) in [("new", 2 * count + width), ("old", count)] {
                    if frame.rels.iter().all(|r| r.name != other) {
                        frame.rels.push(target.rel(other, offset));
                    }
                }
                let action = Column { name: "action".into(), value: Typed::new(Expr::Column(3 * count + width), SqlType::Text) };
                frame.rels.push(Rel { name: MERGE_ACTION.into(), columns: vec![action], table: None, is_value: false });
                Some(self.returned(items, &frame, &ctes)?)
            }
            None => None,
        };
        Ok(Merge { table: table.clone(), plan, cases, returning, checks: completed(target.checks()) })
    }
}
