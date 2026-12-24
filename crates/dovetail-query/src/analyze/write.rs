//! INSERT, UPDATE and DELETE, and the expressions of constraints, defaults and partial indexes.
//!
//! The plan of a statement finds or makes the rows. The database then writes them.

use std::sync::Arc;

use dovetail_common::{Result, SqlType, Value};
use dovetail_sql::{Assignment, At, DeleteStmt, Expr as Ast, InsertSource, InsertStmt, OnConflictAction, OnConflictClause, SelectItem, SelectStmt, UpdateStmt};
use dovetail_sql::{JoinClause, TableAlias, TableFactor};

use super::expr::{Ctx, Place};
use super::{error, Analyzer, Column, Ctes, Frame, Rel, Typed};
use crate::cast::{cast_kind, CastKind};
use crate::plan::{Expr, Join, JoinKind, Plan, Scan, Source, Table};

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
}

#[derive(Debug, Clone)]
pub struct Update {
    pub table: Arc<Table>,
    /// Gives the key of a row, the new values of `columns` and those of the other tables.
    pub plan: Plan,
    pub columns: Vec<usize>,
    pub returning: Option<Returning>,
}

#[derive(Debug, Clone)]
pub struct Delete {
    pub table: Arc<Table>,
    /// Gives the key of a row and the values of the other tables.
    pub plan: Plan,
    pub returning: Option<Returning>,
}

/// Completes expressions that stand outside of a plan.
fn finished(exprs: Vec<Expr>) -> Vec<Expr> {
    let mut plan = Plan::Values(vec![exprs]);
    crate::optimize::finish(&mut plan);
    match plan {
        Plan::Values(mut rows) => rows.pop().unwrap_or_default(),
        _ => vec![],
    }
}

fn rel_of(table: &Arc<Table>, name: &str, offset: usize) -> Rel {
    let column = |(i, c): (usize, &crate::plan::TableColumn)| Column { name: c.name.clone(), value: Typed::new(Expr::Column(offset + i), c.ty.clone()) };
    Rel { name: name.to_owned(), columns: table.columns.iter().enumerate().map(column).collect(), table: Some((table.clone(), offset)), is_value: false }
}

fn frame_of(rels: Vec<Rel>) -> Frame<'static> {
    let visible = rels.iter().flat_map(|r| r.columns.iter().cloned()).collect();
    Frame { rels, visible, ..Frame::default() }
}

fn short_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn find_column(table: &Table, name: &str) -> Result<usize> {
    match table.columns.iter().position(|c| c.name == *name) {
        Some(i) => Ok(i),
        None => error("42703", format!("column \"{name}\" of relation \"{}\" does not exist", table.name)),
    }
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

    /// The value of a DEFAULT, for a column of type `ty`.
    pub fn default_value(&self, e: &Ast, column: &str, ty: &SqlType) -> Result<Expr> {
        let typed = self.stored(&Frame::default(), e, "DEFAULT expressions")?;
        self.assigned(typed, column, ty, "default expression")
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
        if !self.params.borrow().is_empty() {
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

    pub fn insert(&self, stmt: &InsertStmt, target: Target) -> Result<Insert> {
        let table = target.table;
        let columns = match &stmt.columns {
            Some(names) => {
                let columns = names.iter().map(|n| find_column(table, n)).collect::<Result<Vec<_>>>()?;
                if let Some(i) = (1..columns.len()).find(|i| columns[..*i].contains(&columns[*i])) {
                    return error("42701", format!("column \"{}\" specified more than once", names[i]));
                }
                columns
            }
            None => (0..table.columns.len()).collect(),
        };
        let check_count = |count: usize| {
            if count > columns.len() {
                return error("42601", "INSERT has more expressions than target columns");
            }
            if stmt.columns.is_some() && count < columns.len() {
                return error("42601", "INSERT has more target columns than expressions");
            }
            Ok(())
        };
        let refused = |column: usize| {
            let (rule, name) = (&target.rules[column], &table.columns[column].name);
            if rule.generated || rule.identity_always && !stmt.overriding {
                return error("428C9", format!("cannot insert a non-DEFAULT value into column \"{name}\""));
            }
            Ok(())
        };
        let ctes = self.with(&stmt.ctes, None, &vec![])?;
        let bare = Frame::below(None);
        let mut plan = match &stmt.source {
            InsertSource::DefaultValues => {
                Plan::Values(vec![(0..table.columns.len()).map(|c| self.default_of(target, c)).collect::<Result<_>>()?])
            }
            InsertSource::Values(rows) => {
                let mut all = Vec::with_capacity(rows.len());
                for row in rows {
                    if row.len() != rows[0].len() {
                        return error("42601", "VALUES lists must all be the same length");
                    }
                    check_count(row.len())?;
                    let mut values: Vec<Option<Expr>> = vec![None; table.columns.len()];
                    let mut ctx = Ctx::new(&bare, &ctes, Place::Clause("VALUES"));
                    for (e, column) in row.iter().zip(&columns) {
                        if *e != Ast::Default {
                            refused(*column)?;
                            values[*column] = Some(self.value_for(e, table, *column, &mut ctx)?);
                        }
                    }
                    let complete = values.into_iter().enumerate().map(|(c, v)| v.map_or_else(|| self.default_of(target, c), Ok));
                    all.push(complete.collect::<Result<Vec<_>>>()?);
                }
                Plan::Values(all)
            }
            InsertSource::Query(select) => {
                let mut query = self.query(select, None, &ctes)?;
                check_count(query.columns.len())?;
                let mut values: Vec<Option<Expr>> = vec![None; table.columns.len()];
                for (i, column) in columns.iter().take(query.columns.len()).enumerate() {
                    refused(*column)?;
                    let to = &table.columns[*column];
                    if query.columns[i].1 == SqlType::Unknown {
                        self.set_output(&mut query, i, &to.ty.base())?;
                    }
                    let value = Typed::new(Expr::Column(i), query.columns[i].1.clone());
                    values[*column] = Some(self.assigned(value, &to.name, &to.ty, "expression")?);
                }
                let complete = values.into_iter().enumerate().map(|(c, v)| v.map_or_else(|| self.default_of(target, c), Ok));
                Plan::Project { input: Box::new(query.plan), exprs: complete.collect::<Result<_>>()? }
            }
        };
        crate::optimize::finish(&mut plan);
        let name = stmt.alias.as_deref().unwrap_or(short_name(&stmt.table_name));
        let on_conflict = stmt.on_conflict.as_ref().map(|c| self.on_conflict(c, target, name, &ctes)).transpose()?;
        let returning = self.returning(stmt.returning.as_deref(), table, name, Frame::default(), 0, false, &ctes)?;
        Ok(Insert { table: table.clone(), plan, or_replace: stmt.or_replace, on_conflict, returning })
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
            if key_is_storage && target.primary_key == Some(constraint) {
                Some(vec![Arbiter::Key])
            } else {
                match table.indexes.iter().position(|i| i.unique && i.predicate.is_none() && i.name == *constraint) {
                    Some(i) => Some(vec![Arbiter::Index(i)]),
                    None => return error("42704", format!("constraint \"{constraint}\" for table \"{}\" does not exist", table.name)),
                }
            }
        } else if clause.target_columns.is_empty() {
            None
        } else {
            let mut wanted = clause.target_columns.iter().map(|n| find_column(table, n)).collect::<Result<Vec<_>>>()?;
            wanted.sort_unstable();
            wanted.dedup();
            let mut given = vec![];
            if let Some(condition) = &clause.target_where {
                self.check(table, condition, "ON CONFLICT")?.split(&mut given);
            }
            let mut found = vec![];
            if key_is_storage && wanted == table.primary_key {
                found.push(Arbiter::Key);
            }
            for (i, index) in table.indexes.iter().enumerate() {
                let mut columns = index.columns.clone();
                columns.sort_unstable();
                let covered = index.condition.iter().all(|c| given.contains(c));
                if index.unique && columns == wanted && covered {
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
        let frame = frame_of(vec![rel_of(table, name, 0), rel_of(table, "excluded", width)]);
        let (columns, mut values) = self.assignments(assignments, target, &frame, ctes)?;
        if let Some(condition) = where_clause {
            let mut ctx = Ctx::new(&frame, ctes, Place::Clause("WHERE"));
            values.push(self.condition(condition, &mut ctx, "WHERE")?);
        }
        let mut values = finished(values);
        let filter = if where_clause.is_some() { values.pop() } else { None };
        Ok(OnConflict { arbiters, update: Some(ConflictUpdate { columns, values, filter }) })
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
                let column = find_column(table, name)?;
                if columns.contains(&column) {
                    return error("42601", format!("multiple assignments to same column \"{name}\""));
                }
                columns.push(column);
                let rule = &target.rules[column];
                if *value == Ast::Default {
                    values.push(self.default_of(target, column)?);
                    continue;
                }
                if rule.generated || rule.identity_always {
                    return error("428C9", format!("column \"{name}\" can only be updated to DEFAULT"));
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
    fn joined_target(&self, table: &Arc<Table>, name: &str, from: Option<&TableFactor>, joins: &[JoinClause], ctes: &Ctes) -> Result<(Source, Frame<'static>, Frame<'static>, usize)> {
        let count = table.columns.len();
        let mut width = count + 1;
        let mut scan = Scan::new(table.clone(), 0);
        scan.key_slot = Some(count);
        let mut source = Source::Scan(Box::new(scan));
        let own = frame_of(vec![rel_of(table, name, 0)]);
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
                dependent: false,
                id: None,
            }));
        }
        let mut all = own;
        all.rels.extend(others.rels.iter().cloned());
        all.visible.extend(others.visible.iter().cloned());
        Ok((source, all, others, width))
    }

    pub fn update(&self, stmt: &UpdateStmt, target: Target) -> Result<Update> {
        let table = target.table;
        let ctes = self.with(&stmt.ctes, None, &vec![])?;
        let name = stmt.alias.as_deref().unwrap_or(short_name(&stmt.table_name));
        let (source, frame, others, width) = self.joined_target(table, name, stmt.from.as_ref(), &stmt.joins, &ctes)?;
        let (columns, values) = self.assignments(&stmt.assignments, target, &frame, &ctes)?;
        let conditions = self.conditions(stmt.where_clause.as_ref(), &frame, &ctes)?;
        let count = table.columns.len();
        let mut exprs = vec![Expr::Column(count)];
        exprs.extend(values);
        if stmt.returning.is_some() {
            exprs.extend((count + 1..width).map(Expr::Column));
        }
        let mut plan = Plan::Project { input: Box::new(self.optimized(source, conditions, width)), exprs };
        crate::optimize::finish(&mut plan);
        let returning = self.returning(stmt.returning.as_deref(), table, name, others, count + 1, false, &ctes)?;
        Ok(Update { table: table.clone(), plan, columns, returning })
    }

    pub fn delete(&self, stmt: &DeleteStmt, target: Target) -> Result<Delete> {
        let table = target.table;
        let ctes = self.with(&stmt.ctes, None, &vec![])?;
        let name = stmt.alias.as_deref().unwrap_or(short_name(&stmt.table_name));
        let (source, frame, others, width) = self.joined_target(table, name, stmt.using.as_ref(), &stmt.joins, &ctes)?;
        let conditions = self.conditions(stmt.where_clause.as_ref(), &frame, &ctes)?;
        let count = table.columns.len();
        let mut exprs = vec![Expr::Column(count)];
        if stmt.returning.is_some() {
            exprs.extend((count + 1..width).map(Expr::Column));
        }
        let mut plan = Plan::Project { input: Box::new(self.optimized(source, conditions, width)), exprs };
        crate::optimize::finish(&mut plan);
        let returning = self.returning(stmt.returning.as_deref(), table, name, others, count + 1, true, &ctes)?;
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
    fn returning(&self, items: Option<&[SelectItem]>, table: &Arc<Table>, name: &str, mut others: Frame<'static>, first: usize, deleted: bool, ctes: &Ctes) -> Result<Option<Returning>> {
        let Some(items) = items else { return Ok(None) };
        let count = table.columns.len();
        let columns = others.rels.iter_mut().flat_map(|r| &mut r.columns).chain(&mut others.visible);
        columns.for_each(|c| {
            c.value.expr.replace(&mut |e, depth| match e {
                Expr::Column(i) if depth == 0 => Some(Expr::Column(i - first + 2 * count)),
                _ => None,
            });
        });
        let mut frame = frame_of(vec![rel_of(table, name, if deleted { count } else { 0 })]);
        frame.rels.extend(others.rels);
        frame.visible.extend(others.visible);
        for (other, offset) in [("new", 0), ("old", count)] {
            if frame.rels.iter().all(|r| r.name != other) {
                frame.rels.push(rel_of(table, other, offset));
            }
        }
        let mut ctx = Ctx::new(&frame, ctes, Place::Clause("RETURNING"));
        let (mut exprs, mut columns) = (vec![], vec![]);
        for (name, typed) in self.projection(items, &mut ctx)? {
            let ty = if typed.ty == SqlType::Unknown { SqlType::Text } else { typed.ty.clone() };
            exprs.push(self.convert(typed, &ty, false)?);
            columns.push((name, ty));
        }
        Ok(Some(Returning { exprs: finished(exprs), columns }))
    }
}
