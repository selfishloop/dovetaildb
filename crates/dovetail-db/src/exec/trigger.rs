use std::sync::atomic::Ordering as AtomicOrdering;

use dovetail_common::{DovetailError, Result, TableSchema, Value};
use dovetail_sql::{
    parse_sql, Expr, InsertSource, OnConflictAction, SelectItem, SelectStmt, Statement,
    TriggerEvent, TriggerTiming,
};

use crate::Database;

const MAX_TRIGGER_DEPTH: usize = 16;

struct DepthGuard<'a>(&'a Database);

impl<'a> Drop for DepthGuard<'a> {
    fn drop(&mut self) {
        self.0.trigger_depth.fetch_sub(1, AtomicOrdering::AcqRel);
    }
}

/// Fires all registered triggers matching `(table_name, timing, event)` for a single row.
/// Substitutes `NEW.<col>` and `OLD.<col>` references inside each trigger body statement
/// into positional parameters and executes the statement through the SQL engine.
pub(crate) fn fire_triggers(
    db: &Database,
    table_name: &str,
    schema: &TableSchema,
    timing: TriggerTiming,
    event: TriggerEvent,
    old_row: Option<&[Value]>,
    new_row: Option<&[Value]>,
) -> Result<()> {
    if db.trigger_count.load(AtomicOrdering::Acquire) == 0 {
        return Ok(());
    }
    let triggers = db.triggers_for(table_name, timing, event);
    if triggers.is_empty() {
        return Ok(());
    }
    let prev = db.trigger_depth.fetch_add(1, AtomicOrdering::AcqRel);
    let _guard = DepthGuard(db);
    if prev >= MAX_TRIGGER_DEPTH {
        return Err(DovetailError::InvalidArgument(format!(
            "Maximum trigger recursion depth ({}) exceeded on table '{}'",
            MAX_TRIGGER_DEPTH, table_name
        )));
    }

    for trig in triggers {
        for body_sql in &trig.body_sqls {
            let mut stmt = parse_sql(body_sql)?;
            let mut params: Vec<Value> = Vec::new();
            substitute_stmt(&mut stmt, schema, old_row, new_row, &mut params)?;
            db.execute_statement_with_raw(&stmt, &params, None)?;
        }
    }
    Ok(())
}

/// Fires all registered triggers inside an active `Connection` transaction so that trigger side effects
/// join the same MVCC snapshot, undo log, WAL batch, `SAVEPOINT`, and `ROLLBACK`!
pub(crate) fn fire_triggers_in_conn(
    conn: &mut crate::Connection,
    table_name: &str,
    schema: &TableSchema,
    timing: TriggerTiming,
    event: TriggerEvent,
    old_row: Option<&[Value]>,
    new_row: Option<&[Value]>,
) -> Result<()> {
    let db = conn.database().clone();
    if db.trigger_count.load(AtomicOrdering::Acquire) == 0 {
        return Ok(());
    }
    let triggers = db.triggers_for(table_name, timing, event);
    if triggers.is_empty() {
        return Ok(());
    }
    let prev = db.trigger_depth.fetch_add(1, AtomicOrdering::AcqRel);
    let _guard = DepthGuard(&db);
    if prev >= MAX_TRIGGER_DEPTH {
        return Err(DovetailError::InvalidArgument(format!(
            "Maximum trigger recursion depth ({}) exceeded on table '{}'",
            MAX_TRIGGER_DEPTH, table_name
        )));
    }

    for trig in triggers {
        for body_sql in &trig.body_sqls {
            let mut stmt = parse_sql(body_sql)?;
            let mut params: Vec<Value> = Vec::new();
            substitute_stmt(&mut stmt, schema, old_row, new_row, &mut params)?;
            conn.execute_stmt(&stmt, &params)?;
        }
    }
    Ok(())
}

fn substitute_stmt(
    stmt: &mut Statement,
    schema: &TableSchema,
    old_row: Option<&[Value]>,
    new_row: Option<&[Value]>,
    params: &mut Vec<Value>,
) -> Result<()> {
    match stmt {
        Statement::Insert(ins) => {
            match &mut ins.source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for e in row {
                            substitute_expr(e, schema, old_row, new_row, params)?;
                        }
                    }
                }
                InsertSource::Query(q) => {
                    substitute_select(q, schema, old_row, new_row, params)?;
                }
            }
            if let Some(ref mut oc) = ins.on_conflict {
                if let OnConflictAction::DoUpdate(assigns) = &mut oc.action {
                    for (_, e) in assigns {
                        substitute_expr(e, schema, old_row, new_row, params)?;
                    }
                }
            }
        }
        Statement::Update(upd) => {
            for (_, e) in &mut upd.assignments {
                substitute_expr(e, schema, old_row, new_row, params)?;
            }
            if let Some(ref mut w) = upd.where_clause {
                substitute_expr(w, schema, old_row, new_row, params)?;
            }
        }
        Statement::Delete(del) => {
            if let Some(ref mut w) = del.where_clause {
                substitute_expr(w, schema, old_row, new_row, params)?;
            }
        }
        Statement::Select(sel) => {
            substitute_select(sel, schema, old_row, new_row, params)?;
        }
        _ => {}
    }
    Ok(())
}

fn substitute_select(
    sel: &mut SelectStmt,
    schema: &TableSchema,
    old_row: Option<&[Value]>,
    new_row: Option<&[Value]>,
    params: &mut Vec<Value>,
) -> Result<()> {
    for item in &mut sel.projection {
        if let SelectItem::Expr { expr, .. } = item {
            substitute_expr(expr, schema, old_row, new_row, params)?;
        }
    }
    if let Some(ref mut w) = sel.where_clause {
        substitute_expr(w, schema, old_row, new_row, params)?;
    }
    for g in &mut sel.group_by {
        substitute_expr(g, schema, old_row, new_row, params)?;
    }
    if let Some(ref mut h) = sel.having {
        substitute_expr(h, schema, old_row, new_row, params)?;
    }
    for j in &mut sel.joins {
        if let Some(ref mut on) = j.on {
            substitute_expr(on, schema, old_row, new_row, params)?;
        }
    }
    if let Some(ref mut sop) = sel.set_op {
        substitute_select(&mut sop.right, schema, old_row, new_row, params)?;
    }
    Ok(())
}

fn substitute_expr(
    expr: &mut Expr,
    schema: &TableSchema,
    old_row: Option<&[Value]>,
    new_row: Option<&[Value]>,
    params: &mut Vec<Value>,
) -> Result<()> {
    match expr {
        Expr::Column {
            table: Some(tbl),
            name,
        } => {
            if tbl.eq_ignore_ascii_case("NEW") {
                let row = new_row.ok_or_else(|| {
                    DovetailError::InvalidArgument(
                        "NEW.<column> is not available in DELETE triggers".into(),
                    )
                })?;
                let ci = schema.column_index(name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!(
                        "Column 'NEW.{}' not found on '{}'",
                        name, schema.name
                    ))
                })?;
                params.push(row[ci].clone());
                *expr = Expr::Param(params.len());
            } else if tbl.eq_ignore_ascii_case("OLD") {
                let row = old_row.ok_or_else(|| {
                    DovetailError::InvalidArgument(
                        "OLD.<column> is not available in INSERT triggers".into(),
                    )
                })?;
                let ci = schema.column_index(name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!(
                        "Column 'OLD.{}' not found on '{}'",
                        name, schema.name
                    ))
                })?;
                params.push(row[ci].clone());
                *expr = Expr::Param(params.len());
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            substitute_expr(left, schema, old_row, new_row, params)?;
            substitute_expr(right, schema, old_row, new_row, params)?;
        }
        Expr::UnaryOp { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => {
            substitute_expr(inner, schema, old_row, new_row, params)?;
        }
        Expr::InList { expr: inner, list, .. } => {
            substitute_expr(inner, schema, old_row, new_row, params)?;
            for item in list {
                substitute_expr(item, schema, old_row, new_row, params)?;
            }
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            substitute_expr(inner, schema, old_row, new_row, params)?;
            substitute_expr(low, schema, old_row, new_row, params)?;
            substitute_expr(high, schema, old_row, new_row, params)?;
        }
        Expr::Like { expr: inner, pattern, .. } => {
            substitute_expr(inner, schema, old_row, new_row, params)?;
            substitute_expr(pattern, schema, old_row, new_row, params)?;
        }
        Expr::Function { args, filter, .. } => {
            for a in args {
                substitute_expr(a, schema, old_row, new_row, params)?;
            }
            if let Some(f) = filter {
                substitute_expr(f, schema, old_row, new_row, params)?;
            }
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op) = operand {
                substitute_expr(op, schema, old_row, new_row, params)?;
            }
            for (w, t) in when_then {
                substitute_expr(w, schema, old_row, new_row, params)?;
                substitute_expr(t, schema, old_row, new_row, params)?;
            }
            if let Some(el) = else_expr {
                substitute_expr(el, schema, old_row, new_row, params)?;
            }
        }
        Expr::InSubquery { expr: inner, subquery, .. } => {
            substitute_expr(inner, schema, old_row, new_row, params)?;
            substitute_select(subquery, schema, old_row, new_row, params)?;
        }
        Expr::Exists { subquery, .. } | Expr::ScalarSubquery(subquery) => {
            substitute_select(subquery, schema, old_row, new_row, params)?;
        }
        _ => {}
    }
    Ok(())
}
