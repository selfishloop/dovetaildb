//! Writing through views. A statement on a view changes the table below it: the columns of the view stand for
//! expressions over a row of that table, and its conditions choose the rows.

use std::sync::Arc;

use dovetail_common::{DovetailError, Result, SqlType};
use dovetail_sql::{CheckOption, Expr as Ast, SelectItem, SelectStmt, TableFactor};

use super::expr::{Ctx, Place};
use super::write::{frame_of, rel_of, short_name, Target, TargetTable};
use super::{error, Analyzer, Column, Rel, Typed};
use crate::plan::{Expr, Relation, Table};

/// A condition that the rows written through a view must meet.
#[derive(Debug, Clone)]
pub struct ViewCheck {
    /// The name of the view, without its schema.
    pub view: String,
    /// Over the new row of the table.
    pub condition: Expr,
}

/// A view that is written to. All expressions are over a row of the table, in slots from 0.
pub(crate) struct View {
    name: String,
    columns: Vec<Column>,
    /// The column of the table that each column is, if it is nothing else.
    bases: Vec<Option<usize>>,
    /// The conditions of this view and those below, the innermost first.
    filters: Vec<ViewCheck>,
    checks: Vec<ViewCheck>,
}

/// Moves an expression over one row to slots from `offset` on.
fn moved(e: &Expr, offset: usize) -> Expr {
    let mut e = e.clone();
    e.replace(&mut |e, depth| match e {
        Expr::Column(i) if depth == 0 => Some(Expr::Column(i + offset)),
        Expr::Outer { level, index } if depth > 0 && *level == depth => Some(Expr::Outer { level: *level, index: index + offset }),
        _ => None,
    });
    e
}

impl View {
    /// An error if none of its columns can be written to, which only leaves DELETE.
    pub(super) fn check_updatable(&self, what: &str) -> Result<()> {
        if self.bases.iter().any(Option::is_some) {
            return Ok(());
        }
        let why = "views that have no updatable columns are not automatically updatable";
        error("55000", format!("cannot {what} view \"{}\": {why}", self.name))
    }
}

impl Target<'_> {
    /// The table or view as a statement sees it, over a row in slots from `offset` on.
    pub(super) fn rel(&self, name: &str, offset: usize) -> Rel {
        let Some(view) = self.view else { return rel_of(self.table, name, offset) };
        let column = |c: &Column| Column { name: c.name.clone(), value: Typed::new(moved(&c.value.expr, offset), c.value.ty.clone()) };
        Rel { name: name.to_owned(), columns: view.columns.iter().map(column).collect(), table: None, is_value: false }
    }

    pub(super) fn width(&self) -> usize {
        self.view.map_or(self.table.columns.len(), |v| v.columns.len())
    }

    /// The column of the table that the column with this number is.
    pub(super) fn base(&self, i: usize) -> Result<usize> {
        let Some(view) = self.view else { return Ok(i) };
        view.bases[i].ok_or_else(|| {
            DovetailError::sql("0A000", format!("cannot write to column \"{}\" of view \"{}\"", view.columns[i].name, view.name))
        })
    }

    /// The column of the table that a name stands for.
    pub(super) fn column(&self, name: &str) -> Result<usize> {
        let (found, relation) = match self.view {
            Some(view) => (view.columns.iter().position(|c| c.name == *name), &view.name),
            None => (self.table.columns.iter().position(|c| c.name == *name), &self.table.name),
        };
        match found {
            Some(i) => self.base(i),
            None => error("42703", format!("column \"{name}\" of relation \"{relation}\" does not exist")),
        }
    }

    /// Which rows of the table are in the view.
    pub(super) fn filters(&self) -> Vec<Expr> {
        let mut out = vec![];
        self.view.iter().flat_map(|v| &v.filters).for_each(|f| f.condition.clone().split(&mut out));
        out
    }

    /// What a row of the table must meet to be in the view.
    pub(super) fn visible(&self) -> Vec<ViewCheck> {
        self.view.map_or(vec![], |v| v.filters.clone())
    }

    /// The expression of a column that is no column of the table.
    pub(super) fn expression(&self, name: &str) -> Option<Expr> {
        let view = self.view?;
        let i = view.columns.iter().position(|c| c.name == *name)?;
        if view.bases[i].is_some() { None } else { Some(view.columns[i].value.expr.clone()) }
    }

    pub(super) fn checks(&self) -> Vec<ViewCheck> {
        self.view.map_or(vec![], |v| v.checks.clone())
    }
}

/// Why nothing can be written through a query with these parts.
fn obstacle(query: &SelectStmt) -> Option<&'static str> {
    Some(match () {
        _ if query.distinct || !query.distinct_on.is_empty() => "views containing DISTINCT are not automatically updatable",
        _ if !query.group_by.is_empty() || query.grouping_sets.is_some() => "views containing GROUP BY are not automatically updatable",
        _ if query.having.is_some() => "views containing HAVING are not automatically updatable",
        _ if !query.set_ops.is_empty() => "views containing UNION, INTERSECT, or EXCEPT are not automatically updatable",
        _ if !query.ctes.is_empty() => "views containing WITH are not automatically updatable",
        _ if query.limit.is_some() || query.offset.is_some() => "views containing LIMIT or OFFSET are not automatically updatable",
        _ => return None,
    })
}

impl Analyzer<'_> {
    /// The table that a statement writes to, and the view if it does so through one. `what` is what it does,
    /// such as `insert into`.
    pub(super) fn written(&self, name: &str, what: &str) -> Result<(TargetTable, Option<View>)> {
        let refused = match self.db.target(name) {
            Err(e) if e.sqlstate() == "55000" => e,
            Err(e) if e.sqlstate() == "42809" && what == "merge into" => {
                return error("0A000", format!("cannot execute MERGE on relation \"{}\"", short_name(name)));
            }
            found => return found.map(|found| (found, None)),
        };
        let Some(Relation::View { columns, query, check }) = self.db.relation(name)? else { return Err(refused) };
        let short = short_name(name);
        let refuse = |why: &str| DovetailError::sql("55000", format!("cannot {what} view \"{short}\": {why}"));
        if let Some(why) = obstacle(&query) {
            return Err(refuse(why));
        }
        let (Some(TableFactor::Table { name: below, alias, .. }), []) = (&query.from, &query.joins[..]) else {
            return Err(refuse("views that do not select from a single table or view are not automatically updatable"));
        };
        // The places of names are those in the text of the view.
        self.views.borrow_mut().push(name.to_owned());
        let (found, inner) = self.written(below, what).map_err(|e| match e.sqlstate() {
            // A materialized view
            "42809" => refuse("views that do not select from a single table or view are not automatically updatable"),
            _ => e,
        })?;
        let target = found.with(inner.as_ref());
        let mut rel = target.rel(alias.name.as_deref().unwrap_or(short_name(below)), 0);
        rel.columns = self.renamed(&rel.name, rel.columns, alias)?;
        let frame = frame_of(vec![rel]);
        let ctes = vec![];
        let (mut out, mut bases) = (vec![], vec![]);
        for item in &query.projection {
            let mut ctx = Ctx::new(&frame, &ctes, Place::Clause("views that are written to"));
            let made = self.projection(std::slice::from_ref(item), &mut ctx).map_err(|e| match e.sqlstate() {
                "42803" => refuse("views that return aggregate functions are not automatically updatable"),
                "42P20" => refuse("views that return window functions are not automatically updatable"),
                "0A000" => refuse("views that return set-returning functions are not automatically updatable"),
                _ => e,
            })?;
            for (i, (_, value)) in made.into_iter().enumerate() {
                let place = match item {
                    SelectItem::Expr { expr: Ast::Column { name, .. }, .. } => frame.visible.iter().position(|c| c.name == *name),
                    SelectItem::Expr { .. } => None,
                    _ => Some(i),
                };
                bases.push(place.and_then(|i| target.base(i).ok()));
                out.push(match value.ty {
                    SqlType::Unknown => Typed::new(self.convert(value, &SqlType::Text, false)?, SqlType::Text),
                    _ => value,
                });
            }
        }
        let own = match &query.where_clause {
            Some(condition) => {
                let mut ctx = Ctx::new(&frame, &ctes, Place::Clause("WHERE"));
                Some(ViewCheck { view: short.to_owned(), condition: self.condition(condition, &mut ctx, "WHERE")? })
            }
            None => None,
        };
        self.views.borrow_mut().pop();
        let (mut filters, mut checks) = inner.map_or((vec![], vec![]), |v| (v.filters, v.checks));
        filters.extend(own.clone());
        match check {
            Some(CheckOption::Cascaded) => checks.clone_from(&filters),
            Some(CheckOption::Local) => checks.extend(own),
            None => {}
        }
        let columns = columns.into_iter().zip(out).map(|(name, value)| Column { name, value }).collect();
        Ok((found, Some(View { name: short.to_owned(), columns, bases, filters, checks })))
    }

    /// Which columns of a view can be written to. An error if rows cannot be deleted through it either.
    pub fn view_columns(&self, name: &str) -> Result<Vec<bool>> {
        let (found, view) = self.written(name, "write to")?;
        Ok(view.map_or_else(|| vec![true; found.table.columns.len()], |v| v.bases.iter().map(Option::is_some).collect()))
    }
}

/// Completes the conditions, which stand outside of a plan.
pub(super) fn completed(checks: Vec<ViewCheck>) -> Vec<ViewCheck> {
    let (names, conditions): (Vec<_>, Vec<_>) = checks.into_iter().map(|c| (c.view, c.condition)).unzip();
    names.into_iter().zip(super::write::finished(conditions)).map(|(view, condition)| ViewCheck { view, condition }).collect()
}

impl TargetTable {
    pub(super) fn with<'t>(&'t self, view: Option<&'t View>) -> Target<'t> {
        let table: &Arc<Table> = &self.table;
        Target { table, rules: &self.rules, primary_key: self.primary_key.as_deref(), view }
    }
}
