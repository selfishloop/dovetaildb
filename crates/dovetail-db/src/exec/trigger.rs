use std::sync::atomic::Ordering as AtomicOrdering;

use dovetail_common::{DovetailError, Result, TableSchema, Value};
use dovetail_sql::{
    parse_sql, Expr, InsertSource, OnConflictAction, SelectItem, SelectStmt, Statement,
    TriggerEvent, TriggerTiming,
};

use crate::exec::PreparedStatement;
use crate::{Database, TriggerDef};

const MAX_TRIGGER_DEPTH: usize = 16;

/// Pre-parsed and pre-bound trigger body statement (`NEW.<col>` / `OLD.<col>` compiled into `$1..$N`
/// placeholders + `PreparedStatement` with `FastInsertPlan`!), avoiding per-row SQL parsing and AST cloning.
pub(crate) struct CompiledTriggerBody {
    pub(crate) prepared: PreparedStatement,
    /// `(is_new_row, col_idx)` for each `$1..$N` parameter slot.
    pub(crate) bindings: Vec<(bool, usize)>,
}

struct DepthGuard<'a>(&'a Database);

impl<'a> Drop for DepthGuard<'a> {
    fn drop(&mut self) {
        self.0.trigger_depth.fetch_sub(1, AtomicOrdering::AcqRel);
    }
}

fn compile_trigger_bodies(
    db: &Database,
    trig: &TriggerDef,
    schema: &TableSchema,
) -> Result<Vec<CompiledTriggerBody>> {
    let mut compiled = Vec::with_capacity(trig.body_sqls.len());
    for body_sql in &trig.body_sqls {
        let mut stmt = parse_sql(body_sql)?;
        let mut bindings: Vec<(bool, usize)> = Vec::new();
        compile_template_stmt(&mut stmt, schema, &mut bindings)?;
        let prepared = db.prepare_from_stmt(stmt, body_sql.clone());
        compiled.push(CompiledTriggerBody { prepared, bindings });
    }
    Ok(compiled)
}

fn eval_bindings(
    bindings: &[(bool, usize)],
    old_row: Option<&[Value]>,
    new_row: Option<&[Value]>,
    out: &mut Vec<Value>,
) -> Result<()> {
    out.clear();
    out.reserve(bindings.len());
    for &(is_new, ci) in bindings {
        let row = if is_new {
            new_row.ok_or_else(|| {
                DovetailError::InvalidArgument(
                    "NEW.<column> is not available in DELETE triggers".into(),
                )
            })?
        } else {
            old_row.ok_or_else(|| {
                DovetailError::InvalidArgument(
                    "OLD.<column> is not available in INSERT triggers".into(),
                )
            })?
        };
        out.push(row[ci].clone());
    }
    Ok(())
}

/// Fires all registered triggers matching `(table_name, timing, event)` for a single row.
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

    let cur_epoch = db.ddl_epoch.load(AtomicOrdering::Acquire);
    let mut params: Vec<Value> = Vec::new();
    for trig in triggers {
        // Ensure compiled bodies exist for the current DDL epoch (zero parsing on subsequent rows!)
        {
            let guard = trig.compiled_cache.read().unwrap();
            let valid = guard.as_ref().map_or(false, |(ep, _)| *ep == cur_epoch);
            if valid {
                let (_, ref bodies) = guard.as_ref().unwrap();
                for body in bodies {
                    eval_bindings(&body.bindings, old_row, new_row, &mut params)?;
                    db.execute_prepared(&body.prepared, &params)?;
                }
                continue;
            }
        }
        let bodies = compile_trigger_bodies(db, &trig, schema)?;
        for body in &bodies {
            eval_bindings(&body.bindings, old_row, new_row, &mut params)?;
            db.execute_prepared(&body.prepared, &params)?;
        }
        *trig.compiled_cache.write().unwrap() = Some((cur_epoch, bodies));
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

    let cur_epoch = db.ddl_epoch.load(AtomicOrdering::Acquire);
    let mut params: Vec<Value> = Vec::new();
    for trig in triggers {
        {
            let guard = trig.compiled_cache.read().unwrap();
            let valid = guard.as_ref().map_or(false, |(ep, _)| *ep == cur_epoch);
            if valid {
                let (_, ref bodies) = guard.as_ref().unwrap();
                for body in bodies {
                    eval_bindings(&body.bindings, old_row, new_row, &mut params)?;
                    conn.execute_prepared(&body.prepared, &params)?;
                }
                continue;
            }
        }
        let bodies = compile_trigger_bodies(&db, &trig, schema)?;
        for body in &bodies {
            eval_bindings(&body.bindings, old_row, new_row, &mut params)?;
            conn.execute_prepared(&body.prepared, &params)?;
        }
        *trig.compiled_cache.write().unwrap() = Some((cur_epoch, bodies));
    }
    Ok(())
}

fn compile_template_stmt(
    stmt: &mut Statement,
    schema: &TableSchema,
    bindings: &mut Vec<(bool, usize)>,
) -> Result<()> {
    match stmt {
        Statement::Insert(ins) => {
            match &mut ins.source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for e in row {
                            compile_template_expr(e, schema, bindings)?;
                        }
                    }
                }
                InsertSource::Query(q) => {
                    compile_template_select(q, schema, bindings)?;
                }
            }
            if let Some(ref mut oc) = ins.on_conflict {
                if let OnConflictAction::DoUpdate(assigns) = &mut oc.action {
                    for (_, e) in assigns {
                        compile_template_expr(e, schema, bindings)?;
                    }
                }
            }
        }
        Statement::Update(upd) => {
            for (_, e) in &mut upd.assignments {
                compile_template_expr(e, schema, bindings)?;
            }
            if let Some(ref mut w) = upd.where_clause {
                compile_template_expr(w, schema, bindings)?;
            }
        }
        Statement::Delete(del) => {
            if let Some(ref mut w) = del.where_clause {
                compile_template_expr(w, schema, bindings)?;
            }
        }
        Statement::Select(sel) => {
            compile_template_select(sel, schema, bindings)?;
        }
        _ => {}
    }
    Ok(())
}

fn compile_template_select(
    sel: &mut SelectStmt,
    schema: &TableSchema,
    bindings: &mut Vec<(bool, usize)>,
) -> Result<()> {
    for item in &mut sel.projection {
        if let SelectItem::Expr { expr, .. } = item {
            compile_template_expr(expr, schema, bindings)?;
        }
    }
    if let Some(ref mut w) = sel.where_clause {
        compile_template_expr(w, schema, bindings)?;
    }
    for g in &mut sel.group_by {
        compile_template_expr(g, schema, bindings)?;
    }
    if let Some(ref mut h) = sel.having {
        compile_template_expr(h, schema, bindings)?;
    }
    for j in &mut sel.joins {
        if let Some(ref mut on) = j.on {
            compile_template_expr(on, schema, bindings)?;
        }
    }
    if let Some(ref mut sop) = sel.set_op {
        compile_template_select(&mut sop.right, schema, bindings)?;
    }
    Ok(())
}

fn compile_template_expr(
    expr: &mut Expr,
    schema: &TableSchema,
    bindings: &mut Vec<(bool, usize)>,
) -> Result<()> {
    match expr {
        Expr::Column {
            table: Some(tbl),
            name,
        } => {
            if tbl.eq_ignore_ascii_case("NEW") {
                let ci = schema.column_index(name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!(
                        "Column 'NEW.{}' not found on '{}'",
                        name, schema.name
                    ))
                })?;
                bindings.push((true, ci));
                *expr = Expr::Param(bindings.len());
            } else if tbl.eq_ignore_ascii_case("OLD") {
                let ci = schema.column_index(name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!(
                        "Column 'OLD.{}' not found on '{}'",
                        name, schema.name
                    ))
                })?;
                bindings.push((false, ci));
                *expr = Expr::Param(bindings.len());
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            compile_template_expr(left, schema, bindings)?;
            compile_template_expr(right, schema, bindings)?;
        }
        Expr::UnaryOp { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => {
            compile_template_expr(inner, schema, bindings)?;
        }
        Expr::InList { expr: inner, list, .. } => {
            compile_template_expr(inner, schema, bindings)?;
            for item in list {
                compile_template_expr(item, schema, bindings)?;
            }
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            compile_template_expr(inner, schema, bindings)?;
            compile_template_expr(low, schema, bindings)?;
            compile_template_expr(high, schema, bindings)?;
        }
        Expr::Like { expr: inner, pattern, .. } => {
            compile_template_expr(inner, schema, bindings)?;
            compile_template_expr(pattern, schema, bindings)?;
        }
        Expr::Function { args, filter, .. } => {
            for a in args {
                compile_template_expr(a, schema, bindings)?;
            }
            if let Some(f) = filter {
                compile_template_expr(f, schema, bindings)?;
            }
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op) = operand {
                compile_template_expr(op, schema, bindings)?;
            }
            for (w, t) in when_then {
                compile_template_expr(w, schema, bindings)?;
                compile_template_expr(t, schema, bindings)?;
            }
            if let Some(el) = else_expr {
                compile_template_expr(el, schema, bindings)?;
            }
        }
        Expr::InSubquery { expr: inner, subquery, .. } => {
            compile_template_expr(inner, schema, bindings)?;
            compile_template_select(subquery, schema, bindings)?;
        }
        Expr::Exists { subquery, .. } | Expr::ScalarSubquery(subquery) => {
            compile_template_select(subquery, schema, bindings)?;
        }
        _ => {}
    }
    Ok(())
}
