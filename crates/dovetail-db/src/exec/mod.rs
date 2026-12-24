pub mod expr;
pub mod functions;
pub mod hash_join;
mod index_select;
pub mod pipeline;
pub mod stream;
pub mod sys;
pub mod trigger;
pub mod tvf;
pub mod window;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::Arc;

use dovetail_common::{ColumnDef, DataType, DovetailError, Result, TableId, Value};
use dovetail_sql::{
    parse_sql, parse_sql_batch, split_sql_statements, AlterTableOp, BinaryOp, CreateIndexStmt,
    CreateTableStmt, DeleteStmt, Expr, IndexMethod, IndexTarget, InsertSource, InsertStmt,
    Literal, OnConflictAction, SelectItem, SelectStmt, SetOpKind, Statement, TableFactor,
    TableRef, TriggerEvent, TriggerTiming, UpdateStmt,
};
use dovetail_storage::{decode_i64_key, RowView};
use dovetail_txn::Snapshot;

use crate::exec::expr::{
    bind_expr, cast_value, compare_order_by_values, compare_values, eval_bound, is_truthy,
    BoundExpr, RowLayout,
};
use crate::exec::hash_join::{execute_join, flatten_and, FxHashMap, HashKey};
use crate::exec::tvf::{
    bind_expr_with_subqueries, eval_expr_with_correlated_subqueries, eval_json_tvf,
    execute_lateral_tvf_join, has_correlated_subquery,
};
use crate::json_index::IndexKeys;
use crate::{Database, JsonIndex, TableEntry};

/// Result returned by executing any SQL statement against DovetailDB.
#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub rows_affected: u64,
}

impl QueryResult {
    pub fn empty(rows_affected: u64) -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected,
        }
    }
}

/// Merges a sequence of `QueryResult`s from a multi-statement SQL batch into a single summary result.
/// Returns the last result with columns if the batch ends with a query (or a query followed by `COMMIT`),
/// otherwise returns `QueryResult::empty(total_rows_affected)`.
pub(crate) fn merge_batch_results(results: Vec<QueryResult>) -> QueryResult {
    if results.is_empty() {
        return QueryResult::empty(0);
    }
    let mut total_affected = 0u64;
    let mut last_with_cols: Option<QueryResult> = None;
    let mut last_res = QueryResult::empty(0);
    for r in results {
        total_affected = total_affected.saturating_add(r.rows_affected);
        if !r.columns.is_empty() {
            last_with_cols = Some(r.clone());
        }
        last_res = r;
    }
    if !last_res.columns.is_empty() {
        last_res
    } else if last_res.rows_affected == 0 {
        if let Some(cols_res) = last_with_cols {
            cols_res
        } else {
            QueryResult::empty(total_affected)
        }
    } else {
        QueryResult::empty(total_affected)
    }
}

#[derive(Clone)]
pub(crate) struct CachedTableEntry(pub(crate) Arc<TableEntry>);

impl std::fmt::Debug for CachedTableEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CachedTableEntry")
            .field(&self.0.schema.name)
            .finish()
    }
}

/// Precompiled zero-allocation plan for prepared PK point reads:
/// `SELECT <cols|*> FROM tbl [alias] WHERE <pk_col> = $N [LIMIT >= 1]`
#[derive(Debug, Clone)]
pub(crate) struct FastPkSelectPlan {
    pub(crate) ddl_epoch: u64,
    pub(crate) table_id: TableId,
    pub(crate) entry: CachedTableEntry,
    pub(crate) pk_param_idx: usize,
    pub(crate) proj_col_indices: Vec<usize>,
    pub(crate) out_columns: Vec<String>,
}

/// Precompiled zero-allocation plan for simple 1:1 parameterized inserts:
/// `INSERT INTO tbl VALUES ($1, $2, ..., $N)` on constraint-free tables (supports secondary indexes!).
#[derive(Debug, Clone)]
pub(crate) struct FastInsertPlan {
    pub(crate) ddl_epoch: u64,
    pub(crate) table_id: TableId,
    pub(crate) entry: CachedTableEntry,
    pub(crate) pk_col_idx: usize,
    pub(crate) col_types: Vec<DataType>,
    pub(crate) has_indexes: bool,
    pub(crate) or_replace: bool,
}

/// Precompiled zero-allocation plan for simple parameterized PK updates:
/// `UPDATE tbl SET col1 = $1 [, col2 = $2 ...] WHERE <pk_col> = $N` on index-free, constraint-free tables.
#[derive(Debug, Clone)]
pub(crate) struct FastPkUpdatePlan {
    pub(crate) ddl_epoch: u64,
    pub(crate) table_id: TableId,
    pub(crate) entry: CachedTableEntry,
    pub(crate) pk_param_idx: usize,
    pub(crate) assigns: Vec<(usize, DataType, usize)>, // (col_idx, target_dt, param_idx)
    /// When Some, every assigned column is a fixed-width Int64 at `(col_idx, byte_offset, param_idx)`
    /// allowing zero-decode in-place row patching!
    pub(crate) fixed_i64_patches: Option<Vec<(usize, usize, usize)>>,
}

/// Reusable prepared SQL statement holding the pre-parsed AST (zero re-lexing/re-parsing!).
#[derive(Debug, Clone)]
pub struct PreparedStatement {
    pub sql: String,
    pub stmt: Statement,
    pub(crate) extra_stmts: Vec<(Statement, String)>,
    pub(crate) fast_pk_select: Option<FastPkSelectPlan>,
    pub(crate) fast_insert: Option<FastInsertPlan>,
    pub(crate) fast_pk_update: Option<FastPkUpdatePlan>,
}

/// Statements that take `Database::ops` exclusively themselves instead of entering it shared.
pub(crate) fn runs_exclusively(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Vacuum
            | Statement::CreateIndex(_)
            | Statement::AlterTable { .. }
            | Statement::TruncateTable { .. }
    ) || matches!(stmt, Statement::Pragma { name, .. } if name == "integrity_check")
}

impl Database {
    /// Parses and prepares a SQL statement (or multi-statement batch) once for fast repeated execution.
    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        let _op = self.ops.enter();
        let mut parsed = parse_sql_batch(sql)?;
        if parsed.is_empty() {
            return Err(DovetailError::InvalidArgument("Empty SQL statement".into()));
        }
        let (first_stmt, first_raw) = parsed.remove(0);
        let extra_stmts: Vec<(Statement, String)> = parsed
            .into_iter()
            .map(|(s, r)| (s, r.to_owned()))
            .collect();
        let (fast_pk_select, fast_insert, fast_pk_update) = if extra_stmts.is_empty() {
            (
                self.try_compile_fast_pk_select(&first_stmt),
                self.try_compile_fast_insert(&first_stmt),
                self.try_compile_fast_pk_update(&first_stmt),
            )
        } else {
            (None, None, None)
        };
        Ok(PreparedStatement {
            sql: first_raw.to_owned(),
            stmt: first_stmt,
            extra_stmts,
            fast_pk_select,
            fast_insert,
            fast_pk_update,
        })
    }

    pub(crate) fn prepare_from_stmt(&self, stmt: Statement, raw_sql: String) -> PreparedStatement {
        let fast_pk_select = self.try_compile_fast_pk_select(&stmt);
        let fast_insert = self.try_compile_fast_insert(&stmt);
        let fast_pk_update = self.try_compile_fast_pk_update(&stmt);
        PreparedStatement {
            sql: raw_sql,
            stmt,
            extra_stmts: Vec::new(),
            fast_pk_select,
            fast_insert,
            fast_pk_update,
        }
    }

    fn try_compile_fast_pk_select(&self, stmt: &Statement) -> Option<FastPkSelectPlan> {
        let Statement::Select(sel) = stmt else {
            return None;
        };
        if !sel.ctes.is_empty()
            || sel.distinct
            || !sel.distinct_on.is_empty()
            || !sel.joins.is_empty()
            || !sel.group_by.is_empty()
            || sel.grouping_sets.is_some()
            || sel.having.is_some()
            || sel.set_op.is_some()
            || sel.offset.unwrap_or(0) > 0
            || sel.limit == Some(0)
        {
            return None;
        }
        let Some(TableFactor::Table { name, alias }) = sel.from.as_ref() else {
            return None;
        };
        let ddl_epoch = self.ddl_epoch.load(AtomicOrdering::Acquire);
        let tid = self.table_id(name)?;
        let entry = self.get_table(tid).ok()?;
        if entry.constraints.synthetic_pk {
            return None;
        }
        let eff_alias = alias.as_deref().unwrap_or(name.as_str());
        let pk_col_name = &entry.schema.columns[entry.schema.primary_key_col].name;

        // WHERE must be strictly `<pk_col> = $N` (or `$N = <pk_col>`)
        let Expr::BinaryOp {
            left,
            op: BinaryOp::Eq,
            right,
        } = sel.where_clause.as_ref()?
        else {
            return None;
        };
        let col_matches_pk = |e: &Expr| match e {
            Expr::Column { table: None, name: cn } => cn.eq_ignore_ascii_case(pk_col_name),
            Expr::Column {
                table: Some(t),
                name: cn,
            } => (t.eq_ignore_ascii_case(eff_alias) || t.eq_ignore_ascii_case(name))
                && cn.eq_ignore_ascii_case(pk_col_name),
            _ => false,
        };
        let pk_param_idx = match (left.as_ref(), right.as_ref()) {
            (c, Expr::Param(p)) | (Expr::Param(p), c) if *p >= 1 && col_matches_pk(c) => *p - 1,
            _ => return None,
        };

        // Resolve projection strictly to direct column indices (zero expression evaluation needed!)
        let mut proj_col_indices = Vec::new();
        let mut out_columns = Vec::new();
        for item in &sel.projection {
            match item {
                SelectItem::Wildcard => {
                    for (ci, col) in entry.schema.columns.iter().enumerate() {
                        proj_col_indices.push(ci);
                        out_columns.push(col.name.clone());
                    }
                }
                SelectItem::QualifiedWildcard(q)
                    if q.eq_ignore_ascii_case(eff_alias) || q.eq_ignore_ascii_case(name) =>
                {
                    for (ci, col) in entry.schema.columns.iter().enumerate() {
                        proj_col_indices.push(ci);
                        out_columns.push(col.name.clone());
                    }
                }
                SelectItem::Expr {
                    expr: Expr::Column { table, name: cn },
                    alias: col_alias,
                } => {
                    if let Some(t) = table {
                        if !t.eq_ignore_ascii_case(eff_alias) && !t.eq_ignore_ascii_case(name) {
                            return None;
                        }
                    }
                    let ci = entry.schema.column_index(cn)?;
                    proj_col_indices.push(ci);
                    out_columns.push(
                        col_alias
                            .clone()
                            .unwrap_or_else(|| entry.schema.columns[ci].name.clone()),
                    );
                }
                _ => return None,
            }
        }
        if proj_col_indices.is_empty() {
            return None;
        }
        Some(FastPkSelectPlan {
            ddl_epoch,
            table_id: tid,
            entry: CachedTableEntry(entry),
            pk_param_idx,
            proj_col_indices,
            out_columns,
        })
    }

    fn try_compile_fast_insert(&self, stmt: &Statement) -> Option<FastInsertPlan> {
        let Statement::Insert(ins) = stmt else {
            return None;
        };
        if ins.on_conflict.is_some() || ins.returning.is_some() {
            return None;
        }
        let InsertSource::Values(expr_rows) = &ins.source else {
            return None;
        };
        if expr_rows.len() != 1 {
            return None;
        }
        let ddl_epoch = self.ddl_epoch.load(AtomicOrdering::Acquire);
        let tid = self.table_id(&ins.table_name)?;
        let entry = self.get_table(tid).ok()?;
        if let Some(ref cols) = ins.columns {
            if cols.len() != entry.schema.columns.len()
                || !cols
                    .iter()
                    .zip(entry.schema.columns.iter())
                    .all(|(cn, sc)| cn.eq_ignore_ascii_case(&sc.name))
            {
                return None;
            }
        }
        let row_exprs = &expr_rows[0];
        if row_exprs.len() != entry.schema.columns.len() {
            return None;
        }
        let idxs_guard = entry.json_indexes.read().unwrap();
        let has_indexes = !idxs_guard.is_empty();
        // Unique indexes need uniqueness checks -> keep on general path; non-unique indexes use fast path!
        if idxs_guard.values().any(|idx| idx.unique) {
            return None;
        }
        drop(idxs_guard);
        if entry.constraints.synthetic_pk
            || entry.constraints.auto_inc_col.is_some()
            || !entry.constraints.check_exprs.is_empty()
            || !entry.constraints.foreign_keys.is_empty()
            || !entry.constraints.unique_cols.is_empty()
            || !entry.constraints.unique_groups.is_empty()
        {
            return None;
        }
        if !row_exprs
            .iter()
            .enumerate()
            .all(|(ci, e)| matches!(e, Expr::Param(p) if *p == ci + 1))
        {
            return None;
        }
        let col_types = entry
            .schema
            .columns
            .iter()
            .map(|c| c.data_type)
            .collect();
        Some(FastInsertPlan {
            ddl_epoch,
            table_id: tid,
            entry: CachedTableEntry(entry.clone()),
            pk_col_idx: entry.schema.primary_key_col,
            col_types,
            has_indexes,
            or_replace: ins.or_replace,
        })
    }

    fn try_compile_fast_pk_update(&self, stmt: &Statement) -> Option<FastPkUpdatePlan> {
        let Statement::Update(upd) = stmt else {
            return None;
        };
        if upd.from.is_some() || !upd.joins.is_empty() || upd.returning.is_some() {
            return None;
        }
        let ddl_epoch = self.ddl_epoch.load(AtomicOrdering::Acquire);
        let tid = self.table_id(&upd.table_name)?;
        let entry = self.get_table(tid).ok()?;
        if !entry.json_indexes.read().unwrap().is_empty()
            || entry.constraints.synthetic_pk
            || !entry.constraints.check_exprs.is_empty()
            || !entry.constraints.foreign_keys.is_empty()
            || !entry.constraints.unique_cols.is_empty()
            || !entry.constraints.unique_groups.is_empty()
        {
            return None;
        }
        let eff_alias = upd.alias.as_deref().unwrap_or(&upd.table_name);
        let pk_col_idx = entry.schema.primary_key_col;
        let pk_col_name = &entry.schema.columns[pk_col_idx].name;

        let Expr::BinaryOp {
            left,
            op: BinaryOp::Eq,
            right,
        } = upd.where_clause.as_ref()?
        else {
            return None;
        };
        let col_matches_pk = |e: &Expr| match e {
            Expr::Column { table: None, name: cn } => cn.eq_ignore_ascii_case(pk_col_name),
            Expr::Column {
                table: Some(t),
                name: cn,
            } => (t.eq_ignore_ascii_case(eff_alias) || t.eq_ignore_ascii_case(&upd.table_name))
                && cn.eq_ignore_ascii_case(pk_col_name),
            _ => false,
        };
        let pk_param_idx = match (left.as_ref(), right.as_ref()) {
            (c, Expr::Param(p)) | (Expr::Param(p), c) if *p >= 1 && col_matches_pk(c) => *p - 1,
            _ => return None,
        };

        let mut assigns = Vec::with_capacity(upd.assignments.len());
        for (col_name, expr) in &upd.assignments {
            let ci = entry.schema.column_index(col_name)?;
            if ci == pk_col_idx {
                return None; // PK mutation stays on general path
            }
            let Expr::Param(p) = expr else {
                return None;
            };
            if *p == 0 {
                return None;
            }
            assigns.push((ci, entry.schema.columns[ci].data_type, *p - 1));
        }
        if assigns.is_empty() {
            return None;
        }
        let mut fixed_patches = Vec::with_capacity(assigns.len());
        let mut all_fixed_i64 = true;
        for &(ci, dt, pidx) in &assigns {
            if dt == DataType::Int64 {
                if let dovetail_common::ColumnStorage::Fixed { offset, .. } =
                    entry.schema.layouts[ci].storage
                {
                    fixed_patches.push((ci, offset, pidx));
                    continue;
                }
            }
            all_fixed_i64 = false;
            break;
        }
        Some(FastPkUpdatePlan {
            ddl_epoch,
            table_id: tid,
            entry: CachedTableEntry(entry),
            pk_param_idx,
            assigns,
            fixed_i64_patches: if all_fixed_i64 {
                Some(fixed_patches)
            } else {
                None
            },
        })
    }

    #[inline]
    pub(crate) fn exec_fast_pk_select(
        &self,
        plan: &FastPkSelectPlan,
        params: &[Value],
        snap: &Snapshot,
    ) -> Result<Option<QueryResult>> {
        if self.ddl_epoch.load(AtomicOrdering::Acquire) != plan.ddl_epoch {
            return Ok(None);
        }
        let Some(Value::Int64(pk)) = params.get(plan.pk_param_idx) else {
            return Ok(None);
        };
        let row_opt = self.get_projected_row_i64_at_snapshot(
            plan.table_id,
            &plan.entry.0,
            *pk,
            &plan.proj_col_indices,
            snap,
        )?;
        Ok(Some(QueryResult {
            columns: plan.out_columns.clone(),
            rows: match row_opt {
                Some(r) => vec![r],
                None => Vec::new(),
            },
            rows_affected: 0,
        }))
    }

    /// Parses and executes one or more semicolon-separated SQL statements immediately (autocommit).
    pub fn execute_sql(&self, sql: &str) -> Result<QueryResult> {
        self.execute_sql_params(sql, &[])
    }

    /// Executes a semicolon-separated SQL batch and returns every statement's individual `QueryResult`.
    pub fn execute_sql_batch(&self, sql: &str) -> Result<Vec<QueryResult>> {
        let parsed = parse_sql_batch(sql)?;
        let mut results = Vec::with_capacity(parsed.len());
        for (stmt, raw) in parsed {
            results.push(self.execute_statement_with_raw(&stmt, &[], Some(raw))?);
        }
        Ok(results)
    }

    /// Parses and executes one or more semicolon-separated SQL statements with `$1`/`?` bindings.
    pub fn execute_sql_params(&self, sql: &str, params: &[Value]) -> Result<QueryResult> {
        let slices = split_sql_statements(sql);
        match slices.len() {
            0 => Ok(QueryResult::empty(0)),
            1 => {
                let raw = slices[0];
                let stmt = parse_sql(raw)?;
                self.execute_statement_with_raw(&stmt, params, Some(raw))
            }
            _ => {
                let mut results = Vec::with_capacity(slices.len());
                for raw in slices {
                    let stmt = parse_sql(raw)?;
                    results.push(self.execute_statement_with_raw(&stmt, params, Some(raw))?);
                }
                Ok(merge_batch_results(results))
            }
        }
    }

    /// Executes a pre-parsed `PreparedStatement` with parameters (zero lex/parse overhead!).
    pub fn execute_prepared(
        &self,
        prepared: &PreparedStatement,
        params: &[Value],
    ) -> Result<QueryResult> {
        if prepared.extra_stmts.is_empty() {
            if let Some(ref pk_plan) = prepared.fast_pk_select {
                let _op = self.ops.enter();
                let res = self.read_one_row(
                    |snap| self.exec_fast_pk_select(pk_plan, params, snap),
                    |res| res.as_ref().is_some_and(|r| r.rows.is_empty()),
                )?;
                if let Some(res) = res {
                    return Ok(res);
                }
            }
            return self.execute_statement_with_raw(&prepared.stmt, params, Some(&prepared.sql));
        }
        let mut results = Vec::with_capacity(1 + prepared.extra_stmts.len());
        results.push(self.execute_statement_with_raw(
            &prepared.stmt,
            params,
            Some(&prepared.sql),
        )?);
        for (stmt, raw) in &prepared.extra_stmts {
            results.push(self.execute_statement_with_raw(stmt, params, Some(raw))?);
        }
        Ok(merge_batch_results(results))
    }

    pub fn execute_stmt(&self, stmt: &Statement, params: &[Value]) -> Result<QueryResult> {
        self.execute_statement_with_raw(stmt, params, None)
    }

    pub(crate) fn execute_statement_with_raw(
        &self,
        stmt: &Statement,
        params: &[Value],
        raw_sql: Option<&str>,
    ) -> Result<QueryResult> {
        let _op = (!runs_exclusively(stmt)).then(|| self.ops.enter());
        match stmt {
            Statement::CreateTable(ct) => self.exec_create_table(ct, params),
            Statement::DropTable { name, if_exists } => self.exec_drop_table(name, *if_exists),
            Statement::AlterTable { name, op } => {
                self.rewrite_tables(|| self.exec_alter_table(name, op))
            }
            Statement::TruncateTable { name } => {
                self.rewrite_tables(|| self.truncate_table(name))?;
                Ok(QueryResult::empty(0))
            }
            Statement::CreateIndex(ci) => {
                let _exclusive = self.ops.exclusive_unless_nested();
                self.exec_create_index(ci)
            }
            Statement::DropIndex { name, if_exists } => {
                self.drop_index(name, *if_exists)?;
                Ok(QueryResult::empty(0))
            }
            Statement::CreateView {
                name,
                or_replace,
                query,
            } => {
                self.create_view(name, *or_replace, (**query).clone(), raw_sql)?;
                Ok(QueryResult::empty(0))
            }
            Statement::DropView { name, if_exists } => {
                self.drop_view(name, *if_exists)?;
                Ok(QueryResult::empty(0))
            }
            Statement::CreateTrigger(ct) => {
                self.create_trigger(ct, raw_sql)?;
                Ok(QueryResult::empty(0))
            }
            Statement::DropTrigger { name, if_exists } => {
                self.drop_trigger(name, *if_exists)?;
                Ok(QueryResult::empty(0))
            }
            Statement::Insert(ins) => self.exec_insert(ins, params),
            Statement::Update(upd) => self.exec_update(upd, params),
            Statement::Delete(del) => self.exec_delete(del, params),
            Statement::Select(sel) => self.exec_select(sel, params),
            Statement::Checkpoint => {
                self.checkpoint()?;
                Ok(QueryResult::empty(0))
            }
            Statement::Vacuum => {
                let reclaimed = self.vacuum()?;
                Ok(QueryResult {
                    columns: vec!["pages_reclaimed".into()],
                    rows: vec![vec![Value::Int64(reclaimed as i64)]],
                    rows_affected: reclaimed as u64,
                })
            }
            Statement::VacuumInto(path_expr) => {
                let empty_layout = RowLayout {
                    columns: Vec::new(),
                };
                let bound = bind_expr(path_expr, &empty_layout, params)?;
                let val = eval_bound(&bound, &[], &self.json_dict)?;
                let target_path = match val {
                    Value::Text(s) => s,
                    _ => {
                        return Err(DovetailError::InvalidArgument(
                            "VACUUM INTO target path must evaluate to a TEXT string".into(),
                        ));
                    }
                };
                let rows_copied = self.vacuum_into(&target_path)?;
                Ok(QueryResult {
                    columns: vec!["backup_path".into(), "rows_backed_up".into()],
                    rows: vec![vec![Value::Text(target_path), Value::Int64(rows_copied as i64)]],
                    rows_affected: rows_copied,
                })
            }
            Statement::Analyze { table_name } => {
                let stats = self.analyze(table_name.as_deref())?;
                Ok(QueryResult {
                    columns: vec!["table".into(), "row_count".into()],
                    rows: stats
                        .into_iter()
                        .map(|(t, c)| vec![Value::Text(t), Value::Int64(c as i64)])
                        .collect(),
                    rows_affected: 0,
                })
            }
            Statement::Begin
            | Statement::Commit
            | Statement::Rollback
            | Statement::Savepoint(_)
            | Statement::RollbackToSavepoint(_)
            | Statement::ReleaseSavepoint(_) => Err(DovetailError::InvalidArgument(
                "Explicit transaction control (BEGIN/COMMIT/ROLLBACK/SAVEPOINT) requires a stateful Connection (use Connection::new(db))".into(),
            )),
            Statement::Explain(inner) => self.exec_explain(inner, params),
            Statement::ExplainAnalyze(inner) => {
                let mut plan = self.exec_explain(inner, params)?;
                let t0 = std::time::Instant::now();
                let res = self.execute_statement_with_raw(inner, params, None)?;
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                plan.rows.push(vec![Value::Text(format!(
                    "Execution Time: {:.3} ms (actual_rows={}, rows_affected={})",
                    elapsed_ms,
                    res.rows.len(),
                    res.rows_affected
                ))]);
                Ok(plan)
            }
            Statement::Show(kind) => self.exec_show(kind),
            Statement::DescribeTable(name) => self.exec_describe_table(name),
            Statement::Pragma { name, arg } => self.exec_pragma(name, arg.as_deref()),
            Statement::Copy(cp) => self.exec_copy(cp),
        }
    }

    fn exec_create_table(&self, ct: &CreateTableStmt, params: &[Value]) -> Result<QueryResult> {
        if self.table_id(&ct.name).is_some() {
            if ct.if_not_exists {
                return Ok(QueryResult::empty(0));
            }
            return Err(DovetailError::InvalidSchema(format!(
                "Table '{}' already exists",
                ct.name
            )));
        }

        // CTAS: `CREATE [TEMP] TABLE [IF NOT EXISTS] name AS SELECT ...`
        if let Some(ref query) = ct.as_query {
            let res = self.exec_select(query, params)?;
            if res.columns.is_empty() {
                return Err(DovetailError::InvalidSchema(
                    "CREATE TABLE AS SELECT requires at least one output column".into(),
                ));
            }
            let mut cols = Vec::with_capacity(res.columns.len());
            for (ci, cname) in res.columns.iter().enumerate() {
                let mut inferred = DataType::Text;
                for row in &res.rows {
                    if let Some(dt) = row.get(ci).and_then(|v| v.data_type()) {
                        inferred = dt;
                        break;
                    }
                }
                cols.push(ColumnDef::new(cname.clone(), inferred, true));
            }
            let num_cols = cols.len();
            let tid = self.create_table_full(
                ct.name.clone(),
                cols,
                0,
                None,
                vec![None; num_cols],
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                true, // synthetic rowid PK works for ANY SELECT shape!
                ct.temporary,
                Vec::new(),
            )?;
            let entry = self.get_table(tid)?;
            let mut batch = Vec::with_capacity(res.rows.len());
            for mut row in res.rows {
                for (ci, col) in entry.schema.columns.iter().enumerate() {
                    if !matches!(row[ci], Value::Null) && row[ci].data_type() != Some(col.data_type) {
                        row[ci] = cast_value(row[ci].clone(), col.data_type, &self.json_dict)?;
                    }
                }
                let pk = entry
                    .constraints
                    .next_auto_inc
                    .fetch_add(1, AtomicOrdering::AcqRel) as i64;
                batch.push((pk, row));
            }
            let count = batch.len() as u64;
            if !batch.is_empty() {
                self.insert_batch_i64(tid, &batch)?;
            }
            return Ok(QueryResult::empty(count));
        }

        let explicit_single_pk = ct.columns.iter().position(|c| c.primary_key);
        let is_composite_pk = ct.primary_key_cols.len() > 1;
        let pk_col = explicit_single_pk.unwrap_or(0);
        let synthetic_pk = is_composite_pk
            || match explicit_single_pk {
                Some(idx) => ct.columns[idx].data_type != DataType::Int64,
                None => ct
                    .columns
                    .first()
                    .map_or(true, |c| c.data_type != DataType::Int64),
            };

        let auto_inc_col = ct.columns.iter().position(|c| c.auto_increment);
        let mut unique_cols: Vec<usize> = ct
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.unique && !c.primary_key)
            .map(|(i, _)| i)
            .collect();
        // Non-i64 single PRIMARY KEY (e.g. TEXT PRIMARY KEY) enforces uniqueness via backing ScalarBTree!
        if let Some(idx) = explicit_single_pk {
            if synthetic_pk && !unique_cols.contains(&idx) {
                unique_cols.push(idx);
            }
        }

        // Composite PRIMARY KEY (a, b) + composite UNIQUE (c, d) -> unique_groups
        let mut unique_groups: Vec<Vec<usize>> = Vec::new();
        if is_composite_pk {
            let mut pk_indices = Vec::with_capacity(ct.primary_key_cols.len());
            for pname in &ct.primary_key_cols {
                let ci = ct
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(pname))
                    .ok_or_else(|| {
                        DovetailError::InvalidSchema(format!(
                            "PRIMARY KEY column '{}' not found in table '{}'",
                            pname, ct.name
                        ))
                    })?;
                pk_indices.push(ci);
            }
            unique_groups.push(pk_indices);
        }
        for grp in &ct.unique_groups {
            let mut indices = Vec::with_capacity(grp.len());
            for uname in grp {
                let ci = ct
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(uname))
                    .ok_or_else(|| {
                        DovetailError::InvalidSchema(format!(
                            "UNIQUE column '{}' not found in table '{}'",
                            uname, ct.name
                        ))
                    })?;
                indices.push(ci);
            }
            unique_groups.push(indices);
        }

        let mut defaults = Vec::with_capacity(ct.columns.len());
        for c in &ct.columns {
            let def_v = match &c.default_val {
                Some(lit) => {
                    let v = literal_to_value(lit);
                    if matches!(v, Value::Null) || v.data_type() == Some(c.data_type) {
                        Some(v)
                    } else {
                        Some(cast_value(v, c.data_type, &self.json_dict)?)
                    }
                }
                None => None,
            };
            defaults.push(def_v);
        }

        let foreign_keys: Vec<crate::ForeignKeyDef> = ct
            .columns
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                c.foreign_key.as_ref().map(|fk| crate::ForeignKeyDef {
                    col_idx: i,
                    ref_table: fk.ref_table.clone(),
                    ref_col: fk.ref_column.clone(),
                    on_delete: fk.on_delete,
                    on_update: fk.on_update,
                })
            })
            .collect();

        let pg_col_oids: Vec<(u16, i32, i16)> = ct
            .columns
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.pg_type_oid.map(|(oid, sz)| (i as u16, oid, sz)))
            .collect();
        let cols: Vec<ColumnDef> = ct
            .columns
            .iter()
            .map(|c| ColumnDef::new(c.name.clone(), c.data_type, c.nullable))
            .collect();
        self.create_table_full(
            ct.name.clone(),
            cols,
            pk_col,
            auto_inc_col,
            defaults,
            unique_cols,
            unique_groups,
            ct.checks.clone(),
            foreign_keys,
            synthetic_pk,
            ct.temporary,
            pg_col_oids,
        )?;
        Ok(QueryResult::empty(0))
    }

    fn exec_alter_table(&self, table_name: &str, op: &AlterTableOp) -> Result<QueryResult> {
        self.bump_ddl_epoch();
        match op {
            AlterTableOp::AddColumn(col) => {
                let def_v = match &col.default_val {
                    Some(lit) => {
                        let v = literal_to_value(lit);
                        if matches!(v, Value::Null) || v.data_type() == Some(col.data_type) {
                            Some(v)
                        } else {
                            Some(cast_value(v, col.data_type, &self.json_dict)?)
                        }
                    }
                    None => None,
                };
                self.alter_table_add_column(
                    table_name,
                    ColumnDef::new(col.name.clone(), col.data_type, col.nullable),
                    def_v,
                    col.unique,
                    col.pg_type_oid,
                )?;
            }
            AlterTableOp::DropColumn(col_name) => {
                self.alter_table_drop_column(table_name, col_name)?;
            }
            AlterTableOp::RenameTable(new_name) => {
                self.alter_table_rename_table(table_name, new_name)?;
            }
            AlterTableOp::RenameColumn { old_name, new_name } => {
                self.alter_table_rename_column(table_name, old_name, new_name)?;
            }
        }
        Ok(QueryResult::empty(0))
    }

    fn exec_drop_table(&self, name: &str, if_exists: bool) -> Result<QueryResult> {
        let Some(tid) = self.table_id(name) else {
            if if_exists {
                return Ok(QueryResult::empty(0));
            }
            return Err(DovetailError::InvalidSchema(format!(
                "Table '{}' does not exist",
                name
            )));
        };
        self.drop_table(tid, name)?;
        Ok(QueryResult::empty(0))
    }

    fn exec_create_index(&self, ci: &CreateIndexStmt) -> Result<QueryResult> {
        let tid = self.table_id(&ci.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", ci.table_name))
        })?;
        let entry = self.get_table(tid)?;
        let pred = ci.predicate_sql.clone().zip(ci.predicate.clone());
        match (&ci.method, &ci.target) {
            (IndexMethod::Fts, IndexTarget::Column(col_name)) => {
                if ci.unique {
                    return Err(DovetailError::InvalidSchema(
                        "UNIQUE index is not supported for FTS indexes".into(),
                    ));
                }
                let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
                })?;
                self.create_fts_index_with_pred(tid, ci.name.clone(), col_idx, pred)?;
            }
            (IndexMethod::Fts, _) => {
                return Err(DovetailError::InvalidSchema(
                    "FTS index requires a single TEXT column".into(),
                ));
            }
            (IndexMethod::Gin, IndexTarget::Column(col_name)) => {
                if ci.unique {
                    return Err(DovetailError::InvalidSchema(
                        "UNIQUE index is not supported for GIN indexes".into(),
                    ));
                }
                let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
                })?;
                self.create_json_gin_index_with_pred(tid, ci.name.clone(), col_idx, pred)?;
            }
            (_, IndexTarget::JsonPathExpr { column, path }) => {
                let col_idx = entry.schema.column_index(column).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", column))
                })?;
                self.create_json_path_index_with_pred(
                    tid,
                    ci.name.clone(),
                    col_idx,
                    path,
                    pred,
                    ci.unique,
                )?;
            }
            (IndexMethod::BTree, IndexTarget::Column(col_name)) => {
                let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
                })?;
                if entry.schema.columns[col_idx].data_type == DataType::Jsonb {
                    if ci.unique {
                        return Err(DovetailError::InvalidSchema(
                            "UNIQUE index on raw JSONB requires a path expression".into(),
                        ));
                    }
                    self.create_json_gin_index_with_pred(tid, ci.name.clone(), col_idx, pred)?;
                } else {
                    self.create_scalar_index_with_pred(
                        tid,
                        ci.name.clone(),
                        col_idx,
                        pred,
                        ci.unique,
                    )?;
                }
            }
            (_, IndexTarget::Columns(col_names)) => {
                let mut col_indices = Vec::with_capacity(col_names.len());
                for cname in col_names {
                    let col_idx = entry.schema.column_index(cname).ok_or_else(|| {
                        DovetailError::InvalidSchema(format!("Column '{}' not found", cname))
                    })?;
                    col_indices.push(col_idx);
                }
                self.create_composite_index_with_pred(
                    tid,
                    ci.name.clone(),
                    col_indices,
                    pred,
                    ci.unique,
                )?;
            }
        }
        Ok(QueryResult::empty(0))
    }

    /// Detects whether inserting `(pk, row_vals)` conflicts with an existing row on PK, UNIQUE, or Composite PK/UNIQUE.
    pub(crate) fn find_insert_conflict(
        &self,
        entry: &TableEntry,
        tid: TableId,
        pk: i64,
        row_vals: &[Value],
        snap: &Snapshot,
    ) -> Result<Option<(i64, Vec<Value>)>> {
        if !entry.constraints.synthetic_pk {
            if let Some(existing) = self.get_row_i64_at_snapshot(tid, pk, snap)? {
                return Ok(Some((pk, existing)));
            }
        }
        let indexes = entry.json_indexes.read().unwrap();
        for &ucol in &entry.constraints.unique_cols {
            let val = &row_vals[ucol];
            if matches!(val, Value::Null) {
                continue;
            }
            let idx_name = format!(
                "__unique_{}_{}",
                entry.schema.name, entry.schema.columns[ucol].name
            );
            if let Some(idx) = indexes.get(&idx_name) {
                if !idx.unique {
                    for existing_pk in idx.lookup_matching_pks_for_values(&entry.schema, row_vals)? {
                        if let Some(existing) =
                            self.get_row_i64_at_snapshot(tid, existing_pk, snap)?
                        {
                            return Ok(Some((existing_pk, existing)));
                        }
                    }
                }
            }
        }
        for (gi, grp) in entry.constraints.unique_groups.iter().enumerate() {
            if grp.iter().any(|&ci| matches!(row_vals[ci], Value::Null)) {
                continue;
            }
            let idx_name = format!("__unique_grp_{}_{}", entry.schema.name, gi);
            if let Some(idx) = indexes.get(&idx_name) {
                if !idx.unique {
                    for existing_pk in idx.lookup_matching_pks_for_values(&entry.schema, row_vals)? {
                        if let Some(existing) =
                            self.get_row_i64_at_snapshot(tid, existing_pk, snap)?
                        {
                            return Ok(Some((existing_pk, existing)));
                        }
                    }
                }
            }
        }
        for idx in indexes.values() {
            if !idx.unique {
                continue;
            }
            for existing_pk in idx.lookup_matching_pks_for_values(&entry.schema, row_vals)? {
                if let Some(existing) = self.get_row_i64_at_snapshot(tid, existing_pk, snap)? {
                    return Ok(Some((existing_pk, existing)));
                }
            }
        }
        Ok(None)
    }

    /// Evaluates `ON CONFLICT ... DO UPDATE SET ...` with both existing table columns and `EXCLUDED.<col>`.
    pub(crate) fn eval_on_conflict_update(
        &self,
        entry: &TableEntry,
        table_name: &str,
        mut existing_row: Vec<Value>,
        excluded_row: &[Value],
        assigns: &[(String, Expr)],
        params: &[Value],
    ) -> Result<Vec<Value>> {
        let mut combined_layout = RowLayout::from_schema(table_name, &entry.schema);
        for col in &entry.schema.columns {
            combined_layout
                .columns
                .push(("\0excluded".to_string(), col.name.clone()));
        }
        let mut combined_row = Vec::with_capacity(existing_row.len() + excluded_row.len());
        combined_row.extend(existing_row.iter().cloned());
        combined_row.extend(excluded_row.iter().cloned());

        for (col_name, expr) in assigns {
            let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
            })?;
            let be = bind_expr(expr, &combined_layout, params)?;
            let raw = eval_bound(&be, &combined_row, &self.json_dict)?;
            let dt = entry.schema.columns[col_idx].data_type;
            existing_row[col_idx] = if matches!(raw, Value::Null) {
                Value::Null
            } else if raw.data_type() == Some(dt) {
                raw
            } else {
                cast_value(raw, dt, &self.json_dict)?
            };
        }
        Ok(existing_row)
    }

    /// Formats a DML (`INSERT`/`UPDATE`/`DELETE`) result, projecting `RETURNING` items when present.
    pub(crate) fn build_dml_result(
        &self,
        table_name: &str,
        schema: &dovetail_common::TableSchema,
        affected_rows: &[Vec<Value>],
        returning: Option<&[SelectItem]>,
        params: &[Value],
    ) -> Result<QueryResult> {
        let affected = affected_rows.len() as u64;
        let Some(ret_items) = returning else {
            return Ok(QueryResult::empty(affected));
        };
        let layout = RowLayout::from_schema(table_name, schema);
        let mut out_cols = Vec::new();
        let mut bound_projs = Vec::new();
        for item in ret_items {
            match item {
                SelectItem::Wildcard => {
                    for (idx, (ta, cname)) in layout.columns.iter().enumerate() {
                        if ta.starts_with('\0') {
                            continue;
                        }
                        out_cols.push(cname.clone());
                        bound_projs.push(BoundExpr::Column(idx));
                    }
                }
                SelectItem::QualifiedWildcard(tbl) => {
                    for (idx, (ta, cname)) in layout.columns.iter().enumerate() {
                        if ta.eq_ignore_ascii_case(tbl) {
                            out_cols.push(cname.clone());
                            bound_projs.push(BoundExpr::Column(idx));
                        }
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    out_cols.push(alias.clone().unwrap_or_else(|| expr_default_name(expr)));
                    bound_projs.push(bind_expr(expr, &layout, params)?);
                }
            }
        }
        let mut out_rows = Vec::with_capacity(affected_rows.len());
        for row in affected_rows {
            let mut proj = Vec::with_capacity(bound_projs.len());
            for bp in &bound_projs {
                proj.push(eval_bound(bp, row, &self.json_dict)?);
            }
            out_rows.push(proj);
        }
        Ok(QueryResult {
            columns: out_cols,
            rows: out_rows,
            rows_affected: affected,
        })
    }

    fn exec_insert(&self, ins: &InsertStmt, params: &[Value]) -> Result<QueryResult> {
        let tid = self.table_id(&ins.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", ins.table_name))
        })?;
        let entry = self.get_table(tid)?;
        let schema = &entry.schema;
        let empty_layout = RowLayout {
            columns: Vec::new(),
        };
        // Only queries and foreign key checks read rows here.
        let registered = (matches!(ins.source, InsertSource::Query(_))
            || !entry.constraints.foreign_keys.is_empty())
            .then(|| self.txn_mgr.read_snapshot());
        let snap = match &registered {
            Some(snap) => **snap,
            None => self.txn_mgr.read_only_snapshot(),
        };

        let col_map: Option<Vec<usize>> = match &ins.columns {
            Some(names) => {
                let mut m = Vec::with_capacity(names.len());
                for n in names {
                    let idx = schema.column_index(n).ok_or_else(|| {
                        DovetailError::InvalidSchema(format!("Column '{}' not found", n))
                    })?;
                    m.push(idx);
                }
                Some(m)
            }
            None => None,
        };

        let raw_rows: Vec<Vec<Value>> = match &ins.source {
            InsertSource::Values(expr_rows) => {
                let mut out = Vec::with_capacity(expr_rows.len());
                for row_exprs in expr_rows {
                    let mut vals = Vec::with_capacity(row_exprs.len());
                    for e in row_exprs {
                        let bound = bind_expr(e, &empty_layout, params)?;
                        vals.push(eval_bound(&bound, &[], &self.json_dict)?);
                    }
                    out.push(vals);
                }
                out
            }
            InsertSource::Query(q) => self.exec_select_at_snapshot(q, params, &snap)?.rows,
        };

        // If ON CONFLICT is specified, execute atomically inside a single Snapshot Isolation transaction
        // so conflict detection, read-modify-write, per-row locking, and FCW are 100% atomic!
        if let Some(ref conflict) = ins.on_conflict {
            let mut tx = self.begin_txn();
            let tx_snap = tx.snapshot();
            let mut affected_rows = Vec::with_capacity(raw_rows.len());
            let mut after_events: Vec<(TriggerEvent, Option<Vec<Value>>, Vec<Value>)> =
                Vec::with_capacity(raw_rows.len());
            for src_vals in raw_rows {
                let mut row_vals: Vec<Value> = entry
                    .constraints
                    .defaults
                    .iter()
                    .map(|d| d.clone().unwrap_or(Value::Null))
                    .collect();
                for (pos, raw_val) in src_vals.into_iter().enumerate() {
                    let target_col = match &col_map {
                        Some(m) => *m.get(pos).ok_or_else(|| {
                            DovetailError::InvalidArgument("Too many VALUES in INSERT".into())
                        })?,
                        None => pos,
                    };
                    if target_col >= schema.columns.len() {
                        return Err(DovetailError::InvalidArgument(
                            "Too many VALUES in INSERT".into(),
                        ));
                    }
                    let target_dt = schema.columns[target_col].data_type;
                    row_vals[target_col] = if matches!(raw_val, Value::Null) {
                        Value::Null
                    } else if raw_val.data_type() == Some(target_dt) {
                        raw_val
                    } else {
                        cast_value(raw_val, target_dt, &self.json_dict)?
                    };
                }
                if let Some(ai_col) = entry.constraints.auto_inc_col {
                    if matches!(row_vals[ai_col], Value::Null) {
                        let next_id = entry
                            .constraints
                            .next_auto_inc
                            .fetch_add(1, AtomicOrdering::AcqRel) as i64;
                        row_vals[ai_col] = Value::Int64(next_id);
                    } else if let Value::Int64(explicit_id) = row_vals[ai_col] {
                        if explicit_id >= 0 {
                            entry
                                .constraints
                                .next_auto_inc
                                .fetch_max((explicit_id as u64) + 1, AtomicOrdering::AcqRel);
                        }
                    }
                }
                let pk = if entry.constraints.synthetic_pk {
                    entry
                        .constraints
                        .next_auto_inc
                        .fetch_add(1, AtomicOrdering::AcqRel) as i64
                } else {
                    match row_vals[schema.primary_key_col] {
                        Value::Int64(id) => id,
                        _ => {
                            return Err(DovetailError::InvalidArgument(
                                "Primary key must be an integer (BIGINT/INTEGER)".into(),
                            ));
                        }
                    }
                };
                if let Some((conflict_pk, existing_row)) =
                    self.find_insert_conflict(&entry, tid, pk, &row_vals, &tx_snap)?
                {
                    match &conflict.action {
                        OnConflictAction::DoNothing => continue,
                        OnConflictAction::DoUpdate(assigns) => {
                            let updated = self.eval_on_conflict_update(
                                &entry,
                                &ins.table_name,
                                existing_row.clone(),
                                &row_vals,
                                assigns,
                                params,
                            )?;
                            self.enforce_check_constraints(&entry, &updated)?;
                            self.enforce_unique_constraints(&entry, conflict_pk, &updated)?;
                            self.enforce_foreign_keys_on_write(&entry, &updated, &tx_snap)?;
                            trigger::fire_triggers(
                                self,
                                &ins.table_name,
                                schema,
                                TriggerTiming::Before,
                                TriggerEvent::Update,
                                Some(&existing_row),
                                Some(&updated),
                            )?;
                            tx.put_row_i64(tid, conflict_pk, &updated)?;
                            after_events.push((
                                TriggerEvent::Update,
                                Some(existing_row),
                                updated.clone(),
                            ));
                            affected_rows.push(updated);
                            continue;
                        }
                    }
                }
                self.enforce_check_constraints(&entry, &row_vals)?;
                self.enforce_unique_constraints(&entry, pk, &row_vals)?;
                self.enforce_foreign_keys_on_write(&entry, &row_vals, &tx_snap)?;
                trigger::fire_triggers(
                    self,
                    &ins.table_name,
                    schema,
                    TriggerTiming::Before,
                    TriggerEvent::Insert,
                    None,
                    Some(&row_vals),
                )?;
                match tx.insert_row_i64_strict(tid, pk, &row_vals) {
                    Ok(()) => {}
                    Err(DovetailError::DuplicateKey)
                        if matches!(conflict.action, OnConflictAction::DoNothing) =>
                    {
                        continue;
                    }
                    Err(DovetailError::DuplicateKey)
                        if matches!(conflict.action, OnConflictAction::DoUpdate(_)) =>
                    {
                        return Err(DovetailError::TxnAborted(
                            "Snapshot Isolation write-write conflict on UPSERT".into(),
                        ));
                    }
                    Err(e) => return Err(e),
                }
                after_events.push((TriggerEvent::Insert, None, row_vals.clone()));
                affected_rows.push(row_vals);
            }
            tx.commit()?;
            for (ev, old_r, new_r) in &after_events {
                trigger::fire_triggers(
                    self,
                    &ins.table_name,
                    schema,
                    TriggerTiming::After,
                    *ev,
                    old_r.as_deref(),
                    Some(new_r),
                )?;
            }
            return self.build_dml_result(
                &ins.table_name,
                schema,
                &affected_rows,
                ins.returning.as_deref(),
                params,
            );
        }

        let mut batch: Vec<(i64, Vec<Value>)> = Vec::with_capacity(raw_rows.len());
        for src_vals in raw_rows {
            let mut row_vals: Vec<Value> = entry
                .constraints
                .defaults
                .iter()
                .map(|d| d.clone().unwrap_or(Value::Null))
                .collect();
            for (pos, raw_val) in src_vals.into_iter().enumerate() {
                let target_col = match &col_map {
                    Some(m) => *m.get(pos).ok_or_else(|| {
                        DovetailError::InvalidArgument("Too many VALUES in INSERT".into())
                    })?,
                    None => pos,
                };
                if target_col >= schema.columns.len() {
                    return Err(DovetailError::InvalidArgument(
                        "Too many VALUES in INSERT".into(),
                    ));
                }
                let target_dt = schema.columns[target_col].data_type;
                let coerced = if matches!(raw_val, Value::Null) {
                    Value::Null
                } else if raw_val.data_type() == Some(target_dt) {
                    raw_val
                } else {
                    cast_value(raw_val, target_dt, &self.json_dict)?
                };
                row_vals[target_col] = coerced;
            }

            if let Some(ai_col) = entry.constraints.auto_inc_col {
                if matches!(row_vals[ai_col], Value::Null) {
                    let next_id = entry
                        .constraints
                        .next_auto_inc
                        .fetch_add(1, AtomicOrdering::AcqRel) as i64;
                    row_vals[ai_col] = Value::Int64(next_id);
                } else if let Value::Int64(explicit_id) = row_vals[ai_col] {
                    if explicit_id >= 0 {
                        let next_needed = (explicit_id as u64) + 1;
                        entry
                            .constraints
                            .next_auto_inc
                            .fetch_max(next_needed, AtomicOrdering::AcqRel);
                    }
                }
            }

            let pk = if entry.constraints.synthetic_pk {
                entry
                    .constraints
                    .next_auto_inc
                    .fetch_add(1, AtomicOrdering::AcqRel) as i64
            } else {
                match row_vals[schema.primary_key_col] {
                    Value::Int64(id) => id,
                    _ => {
                        return Err(DovetailError::InvalidArgument(
                            "Primary key must be an integer (BIGINT/INTEGER)".into(),
                        ));
                    }
                }
            };
            self.enforce_check_constraints(&entry, &row_vals)?;
            self.enforce_unique_constraints(&entry, pk, &row_vals)?;
            self.enforce_foreign_keys_on_write(&entry, &row_vals, &snap)?;
            batch.push((pk, row_vals));
        }

        if batch.len() > 1 {
            for &ucol in &entry.constraints.unique_cols {
                let mut seen = HashSet::with_capacity(batch.len());
                for (_, row) in &batch {
                    if !matches!(row[ucol], Value::Null)
                        && !seen.insert(HashKey::from_value(&row[ucol]))
                    {
                        return Err(DovetailError::DuplicateKey);
                    }
                }
            }
            for grp in &entry.constraints.unique_groups {
                let mut seen = HashSet::with_capacity(batch.len());
                for (_, row) in &batch {
                    if grp.iter().any(|&ci| matches!(row[ci], Value::Null)) {
                        continue;
                    }
                    let tup = HashKey::Tuple(
                        grp.iter()
                            .map(|&ci| HashKey::from_value(&row[ci]))
                            .collect(),
                    );
                    if !seen.insert(tup) {
                        return Err(DovetailError::DuplicateKey);
                    }
                }
            }
            let indexes = entry.json_indexes.read().unwrap();
            for idx in indexes.values() {
                if !idx.unique {
                    continue;
                }
                let mut seen = HashSet::with_capacity(batch.len());
                for (_, row) in &batch {
                    if !idx.values_match_predicate(schema, row)? {
                        continue;
                    }
                    let key_opt = match &idx.kind {
                        crate::JsonIndexKind::ScalarBTree => {
                            let v = &row[idx.json_col_idx];
                            if matches!(v, Value::Null) {
                                None
                            } else {
                                Some(HashKey::from_value(v))
                            }
                        }
                        crate::JsonIndexKind::CompositeBTree { col_indices } => {
                            if col_indices.iter().any(|&ci| matches!(row[ci], Value::Null)) {
                                None
                            } else {
                                Some(HashKey::Tuple(
                                    col_indices
                                        .iter()
                                        .map(|&ci| HashKey::from_value(&row[ci]))
                                        .collect(),
                                ))
                            }
                        }
                        crate::JsonIndexKind::PathExpression { compiled_path, .. } => {
                            if let Value::Jsonb(ref bytes) = row[idx.json_col_idx] {
                                dovetail_json::DjbRef::new(bytes)
                                    .ok()
                                    .and_then(|d| crate::json_index::json_path_text(d, compiled_path))
                                    .map(HashKey::Text)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    if let Some(k) = key_opt {
                        if !seen.insert(k) {
                            return Err(DovetailError::DuplicateKey);
                        }
                    }
                }
            }
        }

        for (_, row_vals) in &batch {
            trigger::fire_triggers(
                self,
                &ins.table_name,
                schema,
                TriggerTiming::Before,
                TriggerEvent::Insert,
                None,
                Some(row_vals),
            )?;
        }

        if batch.len() == 1 {
            if ins.or_replace {
                let mut tx = self.begin_txn();
                tx.put_row_i64(tid, batch[0].0, &batch[0].1)?;
                tx.commit()?;
            } else {
                self.insert_row_i64_strict(tid, batch[0].0, &batch[0].1)?;
            }
        } else if !batch.is_empty() {
            if ins.or_replace {
                let mut tx = self.begin_txn();
                for (pk, row_vals) in &batch {
                    tx.put_row_i64(tid, *pk, row_vals)?;
                }
                tx.commit()?;
            } else {
                self.insert_batch_i64_strict(tid, &batch)?;
            }
        }
        let inserted_rows: Vec<Vec<Value>> = batch.into_iter().map(|(_, r)| r).collect();
        for row_vals in &inserted_rows {
            trigger::fire_triggers(
                self,
                &ins.table_name,
                schema,
                TriggerTiming::After,
                TriggerEvent::Insert,
                None,
                Some(row_vals),
            )?;
        }
        self.build_dml_result(
            &ins.table_name,
            schema,
            &inserted_rows,
            ins.returning.as_deref(),
            params,
        )
    }

    fn exec_update(&self, upd: &UpdateStmt, params: &[Value]) -> Result<QueryResult> {
        let tid = self.table_id(&upd.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", upd.table_name))
        })?;
        let entry = self.get_table(tid)?;
        let target_alias = upd.alias.as_deref().unwrap_or(&upd.table_name);
        let target_width = entry.schema.columns.len();
        // Manage the entire read-modify-write inside a single atomic Snapshot Isolation transaction
        // (fine-grained per-row locking + First-Committer-Wins + automatic rollback on Drop!).
        let mut tx = self.begin_txn();
        let snap = tx.snapshot();

        let has_triggers = self.trigger_count.load(AtomicOrdering::Acquire) > 0;
        let has_fks = self.has_foreign_keys.load(AtomicOrdering::Acquire);
        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
        let need_returning = upd.returning.is_some();

        // Fast zero-clone single-table UPDATE path (`upd.from.is_none()`): avoids duplicating
        // matched rows 3x (`r_clone`, `old_row.clone()`, `updated_rows`) during bulk churn!
        if upd.from.is_none() {
            let layout = RowLayout::from_schema(target_alias, &entry.schema);
            let matched = self.find_matching_rows(
                tid,
                &entry,
                &layout,
                upd.where_clause.as_ref(),
                params,
                &snap,
            )?;
            let mut bound_assigns = Vec::with_capacity(upd.assignments.len());
            for (col_name, expr) in &upd.assignments {
                let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
                })?;
                let be = bind_expr(expr, &layout, params)?;
                bound_assigns.push((col_idx, entry.schema.columns[col_idx].data_type, be));
            }
            let need_old_row = has_triggers || has_fks;
            let mut updated_rows = if need_returning {
                Vec::with_capacity(matched.len())
            } else {
                Vec::new()
            };
            let mut updated_count = 0u64;
            let mut after_trigger_pairs: Vec<(Vec<Value>, Vec<Value>)> = if has_triggers {
                Vec::with_capacity(matched.len())
            } else {
                Vec::new()
            };
            let mut eval_vals: Vec<Value> = Vec::with_capacity(bound_assigns.len());
            for (old_pk, mut row) in matched {
                eval_vals.clear();
                for &(_, dt, ref be) in &bound_assigns {
                    let raw = eval_bound(be, &row, &self.json_dict)?;
                    let coerced = if matches!(raw, Value::Null) {
                        Value::Null
                    } else if raw.data_type() == Some(dt) {
                        raw
                    } else {
                        cast_value(raw, dt, &self.json_dict)?
                    };
                    eval_vals.push(coerced);
                }
                let old_row_opt = if need_old_row {
                    Some(row.clone())
                } else {
                    None
                };
                for ((col_idx, _, _), val) in bound_assigns.iter().zip(eval_vals.drain(..)) {
                    row[*col_idx] = val;
                }
                let new_pk = if entry.constraints.synthetic_pk {
                    old_pk
                } else {
                    match row[entry.schema.primary_key_col] {
                        Value::Int64(id) => id,
                        _ => continue,
                    }
                };
                self.enforce_check_constraints(&entry, &row)?;
                self.enforce_unique_constraints(&entry, old_pk, &row)?;
                if new_pk != old_pk {
                    if self.get_row_i64_at_snapshot(tid, new_pk, &snap)?.is_some() {
                        return Err(DovetailError::DuplicateKey);
                    }
                }
                if has_fks || !entry.constraints.foreign_keys.is_empty() {
                    self.enforce_foreign_keys_on_write(&entry, &row, &snap)?;
                }
                if has_triggers {
                    trigger::fire_triggers(
                        self,
                        &upd.table_name,
                        &entry.schema,
                        TriggerTiming::Before,
                        TriggerEvent::Update,
                        old_row_opt.as_deref(),
                        Some(&row),
                    )?;
                }
                if has_fks {
                    self.enforce_foreign_keys_on_update(
                        &upd.table_name,
                        &entry.schema,
                        old_row_opt.as_ref().unwrap(),
                        &row,
                        &snap,
                    )?;
                }
                if new_pk != old_pk {
                    tx.delete_row_i64_entry(tid, &entry, has_indexes, old_pk)?;
                }
                tx.put_row_i64_entry(tid, &entry, has_indexes, new_pk, &row)?;
                if has_triggers {
                    after_trigger_pairs.push((old_row_opt.unwrap(), row.clone()));
                }
                if need_returning {
                    updated_rows.push(row);
                }
                updated_count += 1;
            }
            tx.commit()?;
            for (old_row, new_row) in &after_trigger_pairs {
                trigger::fire_triggers(
                    self,
                    &upd.table_name,
                    &entry.schema,
                    TriggerTiming::After,
                    TriggerEvent::Update,
                    Some(old_row),
                    Some(new_row),
                )?;
            }
            if !need_returning {
                return Ok(QueryResult::empty(updated_count));
            }
            return self.build_dml_result(
                &upd.table_name,
                &entry.schema,
                &updated_rows,
                upd.returning.as_deref(),
                params,
            );
        }

        // Pairs of (old_pk, old_target_row, full_eval_row) and eval_layout (UPDATE ... FROM ...)
        let (eval_layout, eval_rows): (RowLayout, Vec<(i64, Vec<Value>, Vec<Value>)>) = {
            let from_factor = upd.from.as_ref().unwrap();
            let target_layout = RowLayout::from_schema(target_alias, &entry.schema);
            let all_target = self.scan_table_rows_with_pk_and_filter(
                tid,
                &entry,
                &target_layout,
                None,
                params,
                &snap,
            )?;
            // Prepend hidden `\0__upd_pk` slot at index 0 so we recover exact PK after join!
            let mut cur_layout = RowLayout {
                columns: Vec::with_capacity(1 + target_width),
            };
            cur_layout
                .columns
                .push(("\0__upd_pk".to_string(), "__pk".to_string()));
            cur_layout.columns.extend(target_layout.columns.clone());
            let mut cur_rows: Vec<Vec<Value>> = all_target
                .into_iter()
                .map(|(pk, row)| {
                    let mut v = Vec::with_capacity(1 + target_width);
                    v.push(Value::Int64(pk));
                    v.extend(row);
                    v
                })
                .collect();

            let empty_ctes = HashMap::new();
            let (f_layout, f_rows, _) =
                self.load_table_factor(from_factor, Vec::new(), params, &snap, &empty_ctes)?;
            let (next_l, next_r) = execute_join(
                dovetail_sql::JoinType::Cross,
                &cur_layout,
                cur_rows,
                &f_layout,
                f_rows,
                None,
                params,
                &self.json_dict,
            )?;
            cur_layout = next_l;
            cur_rows = next_r;
            for join in &upd.joins {
                let (r_layout, r_rows, _) = self.load_table_factor(
                    &join.right,
                    Vec::new(),
                    params,
                    &snap,
                    &empty_ctes,
                )?;
                let (nl, nr) = self.apply_join_clause(
                    join,
                    cur_layout,
                    cur_rows,
                    r_layout,
                    r_rows,
                    params,
                )?;
                cur_layout = nl;
                cur_rows = nr;
            }
            if let Some(ref w) = upd.where_clause {
                let bw = bind_expr(w, &cur_layout, params)?;
                crate::exec::expr::retain_matching(&mut cur_rows, &bw, &self.json_dict)?;
            }
            let mut seen_pks = HashSet::new();
            let mut pairs = Vec::new();
            for full_row in cur_rows {
                let Value::Int64(pk) = full_row[0] else {
                    continue;
                };
                if seen_pks.insert(pk) {
                    let old_target = full_row[1..=target_width].to_vec();
                    pairs.push((pk, old_target, full_row));
                }
            }
            (cur_layout, pairs)
        };

        let mut bound_assigns = Vec::with_capacity(upd.assignments.len());
        for (col_name, expr) in &upd.assignments {
            let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
            })?;
            let be = bind_expr(expr, &eval_layout, params)?;
            bound_assigns.push((col_idx, entry.schema.columns[col_idx].data_type, be));
        }

        let mut updated_rows = if need_returning {
            Vec::with_capacity(eval_rows.len())
        } else {
            Vec::new()
        };
        let mut updated_count = 0u64;
        let mut after_trigger_pairs: Vec<(Vec<Value>, Vec<Value>)> = if has_triggers {
            Vec::with_capacity(eval_rows.len())
        } else {
            Vec::new()
        };
        for (old_pk, old_row, eval_row) in eval_rows {
            let mut new_row = old_row.clone();
            for (col_idx, dt, be) in &bound_assigns {
                let raw = eval_bound(be, &eval_row, &self.json_dict)?;
                new_row[*col_idx] = if matches!(raw, Value::Null) {
                    Value::Null
                } else if raw.data_type() == Some(*dt) {
                    raw
                } else {
                    cast_value(raw, *dt, &self.json_dict)?
                };
            }
            let new_pk = if entry.constraints.synthetic_pk {
                old_pk
            } else {
                match new_row[entry.schema.primary_key_col] {
                    Value::Int64(id) => id,
                    _ => continue,
                }
            };
            self.enforce_check_constraints(&entry, &new_row)?;
            self.enforce_unique_constraints(&entry, old_pk, &new_row)?;
            if new_pk != old_pk {
                if self.get_row_i64_at_snapshot(tid, new_pk, &snap)?.is_some() {
                    return Err(DovetailError::DuplicateKey);
                }
            }
            self.enforce_foreign_keys_on_write(&entry, &new_row, &snap)?;
            if has_triggers {
                trigger::fire_triggers(
                    self,
                    &upd.table_name,
                    &entry.schema,
                    TriggerTiming::Before,
                    TriggerEvent::Update,
                    Some(&old_row),
                    Some(&new_row),
                )?;
            }
            self.enforce_foreign_keys_on_update(
                &upd.table_name,
                &entry.schema,
                &old_row,
                &new_row,
                &snap,
            )?;
            if new_pk != old_pk {
                tx.delete_row_i64_entry(tid, &entry, has_indexes, old_pk)?;
            }
            tx.put_row_i64_entry(tid, &entry, has_indexes, new_pk, &new_row)?;
            if has_triggers {
                after_trigger_pairs.push((old_row, new_row.clone()));
            }
            if need_returning {
                updated_rows.push(new_row);
            }
            updated_count += 1;
        }
        tx.commit()?;
        for (old_row, new_row) in &after_trigger_pairs {
            trigger::fire_triggers(
                self,
                &upd.table_name,
                &entry.schema,
                TriggerTiming::After,
                TriggerEvent::Update,
                Some(old_row),
                Some(new_row),
            )?;
        }

        if !need_returning {
            return Ok(QueryResult::empty(updated_count));
        }
        self.build_dml_result(
            &upd.table_name,
            &entry.schema,
            &updated_rows,
            upd.returning.as_deref(),
            params,
        )
    }

    fn exec_delete(&self, del: &DeleteStmt, params: &[Value]) -> Result<QueryResult> {
        let tid = self.table_id(&del.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", del.table_name))
        })?;
        let entry = self.get_table(tid)?;
        let target_alias = del.alias.as_deref().unwrap_or(&del.table_name);
        let target_width = entry.schema.columns.len();
        // Manage the entire scan-and-delete inside a single atomic Snapshot Isolation transaction
        // (fine-grained per-row locking + First-Committer-Wins + automatic rollback on Drop!).
        let mut tx = self.begin_txn();
        let snap = tx.snapshot();

        // Zero-decode fast path for single-table PK-range DELETE when no triggers, FKs, or RETURNING!
        if del.using.is_none()
            && del.returning.is_none()
            && self.trigger_count.load(AtomicOrdering::Acquire) == 0
            && !self.has_foreign_keys.load(AtomicOrdering::Acquire)
            && entry.constraints.foreign_keys.is_empty()
        {
            if let Some(w) = del.where_clause.as_ref() {
                if let Some((start_k, end_k, exact_match)) =
                    try_extract_pk_range(w, &entry, target_alias, params)
                {
                    if exact_match {
                        let vis = self.txn_mgr.visibility_guard();
                        let schema = &entry.schema;
                        let mut pks: Vec<i64> = Vec::new();
                        let mut fallback_keys: Vec<Vec<u8>> = Vec::new();
                        entry.tree.scan_range(
                            start_k.as_ref().map(|k| k.as_slice()),
                            end_k.as_ref().map(|k| k.as_slice()),
                            |k, bytes| {
                                if k.len() == 8 {
                                    if let Ok(view) = RowView::new(bytes, schema) {
                                        if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                                            let mut pk_be = [0u8; 8];
                                            pk_be.copy_from_slice(k);
                                            pks.push(decode_i64_key(&pk_be));
                                        } else if vis.may_have_older_version(view.xmin(), &snap) {
                                            fallback_keys.push(k.to_vec());
                                        }
                                    }
                                }
                                true
                            },
                        )?;
                        drop(vis);
                        for k in fallback_keys {
                            if k.len() == 8
                                && self.find_older_version(&entry, &k, &snap)?
                                    .is_some()
                            {
                                let mut pk_be = [0u8; 8];
                                pk_be.copy_from_slice(&k);
                                pks.push(decode_i64_key(&pk_be));
                            }
                        }
                        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
                        let mut deleted = 0u64;
                        for pk in pks {
                            if tx.delete_row_i64_entry(tid, &entry, has_indexes, pk)? {
                                deleted += 1;
                            }
                        }
                        tx.commit()?;
                        return Ok(QueryResult::empty(deleted));
                    }
                }
            }
        }

        let matched: MatchedRows = if let Some(ref using_factor) = del.using {
            // Multi-table `DELETE FROM tbl [alias] USING other [JOIN ...] WHERE ...`
            let target_layout = RowLayout::from_schema(target_alias, &entry.schema);
            let all_target = self.scan_table_rows_with_pk_and_filter(
                tid,
                &entry,
                &target_layout,
                None,
                params,
                &snap,
            )?;
            let mut cur_layout = RowLayout {
                columns: Vec::with_capacity(1 + target_width),
            };
            cur_layout
                .columns
                .push(("\0__del_pk".to_string(), "__pk".to_string()));
            cur_layout.columns.extend(target_layout.columns.clone());
            let mut cur_rows: Vec<Vec<Value>> = all_target
                .into_iter()
                .map(|(pk, row)| {
                    let mut v = Vec::with_capacity(1 + target_width);
                    v.push(Value::Int64(pk));
                    v.extend(row);
                    v
                })
                .collect();

            let empty_ctes = HashMap::new();
            let (u_layout, u_rows, _) =
                self.load_table_factor(using_factor, Vec::new(), params, &snap, &empty_ctes)?;
            let (next_l, next_r) = execute_join(
                dovetail_sql::JoinType::Cross,
                &cur_layout,
                cur_rows,
                &u_layout,
                u_rows,
                None,
                params,
                &self.json_dict,
            )?;
            cur_layout = next_l;
            cur_rows = next_r;
            for join in &del.joins {
                let (r_layout, r_rows, _) =
                    self.load_table_factor(&join.right, Vec::new(), params, &snap, &empty_ctes)?;
                let (nl, nr) = self.apply_join_clause(
                    join,
                    cur_layout,
                    cur_rows,
                    r_layout,
                    r_rows,
                    params,
                )?;
                cur_layout = nl;
                cur_rows = nr;
            }
            if let Some(ref w) = del.where_clause {
                let bw = bind_expr(w, &cur_layout, params)?;
                crate::exec::expr::retain_matching(&mut cur_rows, &bw, &self.json_dict)?;
            }
            let mut seen_pks = HashSet::new();
            let mut out = Vec::new();
            for full_row in cur_rows {
                if let Value::Int64(pk) = full_row[0] {
                    if seen_pks.insert(pk) {
                        out.push((pk, full_row[1..=target_width].to_vec()));
                    }
                }
            }
            out.into()
        } else {
            let layout = RowLayout::from_schema(target_alias, &entry.schema);
            self.find_matching_rows(
                tid,
                &entry,
                &layout,
                del.where_clause.as_ref(),
                params,
                &snap,
            )?
        };

        let has_triggers = self.trigger_count.load(AtomicOrdering::Acquire) > 0;
        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
        let need_rows = has_triggers || del.returning.is_some();
        let mut deleted_rows = if need_rows {
            Vec::with_capacity(matched.len())
        } else {
            Vec::new()
        };
        let mut deleted_count = 0u64;
        for (pk, row) in matched {
            self.enforce_foreign_keys_on_delete(&del.table_name, &entry.schema, &row, &snap)?;
            if has_triggers {
                trigger::fire_triggers(
                    self,
                    &del.table_name,
                    &entry.schema,
                    TriggerTiming::Before,
                    TriggerEvent::Delete,
                    Some(&row),
                    None,
                )?;
            }
            if tx.delete_row_i64_entry(tid, &entry, has_indexes, pk)? {
                if need_rows {
                    deleted_rows.push(row);
                }
                deleted_count += 1;
            }
        }
        tx.commit()?;
        if has_triggers {
            for row in &deleted_rows {
                trigger::fire_triggers(
                    self,
                    &del.table_name,
                    &entry.schema,
                    TriggerTiming::After,
                    TriggerEvent::Delete,
                    Some(row),
                    None,
                )?;
            }
        }
        if del.returning.is_none() {
            return Ok(QueryResult::empty(deleted_count));
        }
        self.build_dml_result(
            &del.table_name,
            &entry.schema,
            &deleted_rows,
            del.returning.as_deref(),
            params,
        )
    }

    /// Executes a `JoinClause` supporting `ON`, `USING (...)`, `NATURAL JOIN`, and `FULL OUTER JOIN`.
    pub(crate) fn apply_join_clause(
        &self,
        join: &dovetail_sql::JoinClause,
        cur_layout: RowLayout,
        cur_rows: Vec<Vec<Value>>,
        r_layout: RowLayout,
        r_rows: Vec<Vec<Value>>,
        params: &[Value],
    ) -> Result<(RowLayout, Vec<Vec<Value>>)> {
        let mut merged_cols: Vec<String> = Vec::new();
        let effective_on: Option<Expr> = if join.natural || !join.using_cols.is_empty() {
            let common_names: Vec<String> = if join.natural {
                let mut names = Vec::new();
                for (lta, lname) in &cur_layout.columns {
                    if lta.starts_with('\0') {
                        continue;
                    }
                    if r_layout
                        .columns
                        .iter()
                        .any(|(rta, rname)| !rta.starts_with('\0') && rname.eq_ignore_ascii_case(lname))
                        && !names.iter().any(|n: &String| n.eq_ignore_ascii_case(lname))
                    {
                        names.push(lname.clone());
                    }
                }
                names
            } else {
                join.using_cols.clone()
            };

            let mut eqs: Vec<Expr> = Vec::with_capacity(common_names.len());
            for cname in &common_names {
                let l_col = cur_layout
                    .columns
                    .iter()
                    .find(|(ta, cn)| !ta.starts_with('\0') && cn.eq_ignore_ascii_case(cname))
                    .ok_or_else(|| {
                        DovetailError::InvalidArgument(format!(
                            "JOIN USING/NATURAL column '{}' not found on left side",
                            cname
                        ))
                    })?;
                let r_col = r_layout
                    .columns
                    .iter()
                    .find(|(ta, cn)| !ta.starts_with('\0') && cn.eq_ignore_ascii_case(cname))
                    .ok_or_else(|| {
                        DovetailError::InvalidArgument(format!(
                            "JOIN USING/NATURAL column '{}' not found on right side",
                            cname
                        ))
                    })?;
                eqs.push(Expr::BinaryOp {
                    left: Box::new(Expr::Column {
                        table: Some(l_col.0.clone()),
                        name: l_col.1.clone(),
                    }),
                    op: BinaryOp::Eq,
                    right: Box::new(Expr::Column {
                        table: Some(r_col.0.clone()),
                        name: r_col.1.clone(),
                    }),
                });
                merged_cols.push(cname.clone());
            }
            combine_and(eqs)
        } else {
            join.on.clone()
        };

        let left_width = cur_layout.columns.len();
        let (mut next_layout, mut next_rows) = execute_join(
            join.join_type,
            &cur_layout,
            cur_rows,
            &r_layout,
            r_rows,
            effective_on.as_ref(),
            params,
            &self.json_dict,
        )?;

        // PostgreSQL/SQLite NATURAL & USING semantics: coalesce merged key into left column and hide duplicate right column!
        for cname in &merged_cols {
            let l_idx = next_layout.columns[..left_width]
                .iter()
                .position(|(ta, cn)| !ta.starts_with('\0') && cn.eq_ignore_ascii_case(cname));
            let r_idx = next_layout.columns[left_width..]
                .iter()
                .position(|(ta, cn)| !ta.starts_with('\0') && cn.eq_ignore_ascii_case(cname))
                .map(|p| left_width + p);
            if let (Some(li), Some(ri)) = (l_idx, r_idx) {
                for row in &mut next_rows {
                    if matches!(row[li], Value::Null) && !matches!(row[ri], Value::Null) {
                        row[li] = row[ri].clone();
                    }
                }
                // Prefix right duplicate table alias with '\0' so SELECT * and unqualified col name resolve cleanly!
                next_layout.columns[ri].0 = format!("\0{}", next_layout.columns[ri].0);
            }
        }

        Ok((next_layout, next_rows))
    }

    fn exec_explain(&self, inner: &Statement, params: &[Value]) -> Result<QueryResult> {
        let mut lines: Vec<String> = Vec::new();
        match inner {
            Statement::Select(sel) => {
                for cte in &sel.ctes {
                    lines.push(format!("CTE Materialize({})", cte.name));
                }
                if let Some(from) = &sel.from {
                    let plan_scan = match from {
                        TableFactor::Table { name, .. } => {
                            if let Some(tid) = self.table_id(name) {
                                if let Ok(entry) = self.get_table(tid) {
                                    let stats = entry
                                        .constraints
                                        .stats_row_count
                                        .load(AtomicOrdering::Relaxed);
                                    let base = self.describe_access_path(
                                        &entry,
                                        from,
                                        sel.where_clause.as_ref(),
                                        params,
                                    );
                                    if stats > 0 {
                                        format!("{} [est_rows={}]", base, stats)
                                    } else {
                                        base
                                    }
                                } else {
                                    format!("TableScan({})", name)
                                }
                            } else if self.get_view(name).is_some() {
                                format!("ViewScan({})", name)
                            } else {
                                format!("CTEScan({})", name)
                            }
                        }
                        TableFactor::Subquery { alias, .. } => format!("SubqueryScan({})", alias),
                        TableFactor::TableFunction { name, alias, .. } => {
                            format!("TableFunctionScan({} AS {})", name, alias.as_deref().unwrap_or(name))
                        }
                    };
                    lines.push(plan_scan);
                    for j in &sel.joins {
                        match &j.right {
                            TableFactor::TableFunction { name, .. } => {
                                lines.push(format!(
                                    "-> {:?} LateralJsonTVFJoin({})",
                                    j.join_type, name
                                ));
                            }
                            other => {
                                lines.push(format!(
                                    "-> {:?} HashJoin (BloomFilter Pushdown) with {} [ON {:?}]",
                                    j.join_type,
                                    other.effective_name(),
                                    j.on.is_some()
                                ));
                            }
                        }
                    }
                } else {
                    lines.push("ConstantProjection".into());
                }
                if !sel.group_by.is_empty() || has_aggregates(&sel.projection) {
                    lines.push("-> HashAggregate (FxHash)".into());
                }
                if window::has_window_functions(&sel.projection) {
                    lines.push("-> WindowAggregate (Partition/Order)".into());
                }
                if let Some(ref sop) = sel.set_op {
                    lines.push(format!("-> SetOp({:?}, all={})", sop.op, sop.all));
                }
                if !sel.order_by.is_empty() {
                    lines.push("-> Sort".into());
                }
                if let Some(lim) = sel.limit {
                    lines.push(format!("-> Limit({})", lim));
                }
            }
            other => {
                lines.push(format!("Statement: {:?}", other));
            }
        }
        Ok(QueryResult {
            columns: vec!["QUERY PLAN".into()],
            rows: lines.into_iter().map(|l| vec![Value::Text(l)]).collect(),
            rows_affected: 0,
        })
    }

    fn describe_access_path(
        &self,
        entry: &TableEntry,
        from: &TableRef,
        where_clause: Option<&Expr>,
        params: &[Value],
    ) -> String {
        let tbl_name = from.table_name().unwrap_or(from.effective_name());
        if let Some(w) = where_clause {
            if let Some(pk) = try_extract_pk_eq(w, entry, from.effective_name(), params) {
                return format!("OLTP Fast-Path PK B+Tree PointLookup({} id={})", tbl_name, pk);
            }
            if let Some((idx_name, vals)) =
                try_match_composite_btree_index(w, entry, from.effective_name(), params)
            {
                let is_partial = entry
                    .json_indexes
                    .read()
                    .unwrap()
                    .get(&idx_name)
                    .map_or(false, |i| i.predicate.is_some());
                let tag = if is_partial { "Partial " } else { "" };
                return format!(
                    "{}Composite B+Tree IndexScan({}.{} [{} prefix cols])",
                    tag,
                    tbl_name,
                    idx_name,
                    vals.len()
                );
            }
            if let Some((idx_name, q)) =
                try_match_scalar_btree_index(w, entry, from.effective_name(), params)
            {
                let is_partial = entry
                    .json_indexes
                    .read()
                    .unwrap()
                    .get(&idx_name)
                    .map_or(false, |i| i.predicate.is_some());
                let tag = if is_partial { "Partial " } else { "" };
                return format!(
                    "{}Scalar B+Tree IndexScan({}.{} [{:?}])",
                    tag, tbl_name, idx_name, q
                );
            }
            if let Some((idx_name, val)) =
                try_match_json_expr_index(w, entry, from.effective_name(), params)
            {
                let is_partial = entry
                    .json_indexes
                    .read()
                    .unwrap()
                    .get(&idx_name)
                    .map_or(false, |i| i.predicate.is_some());
                let tag = if is_partial { "Partial " } else { "" };
                return format!(
                    "{}JSON Expression B+Tree IndexScan({}.{} = '{}')",
                    tag, tbl_name, idx_name, val
                );
            }
            if let Some((idx_name, _)) =
                try_match_json_gin_index(w, entry, from.effective_name(), params)
            {
                let is_partial = entry
                    .json_indexes
                    .read()
                    .unwrap()
                    .get(&idx_name)
                    .map_or(false, |i| i.predicate.is_some());
                let tag = if is_partial { "Partial " } else { "" };
                return format!(
                    "{}JSON GIN Inverted Path IndexScan({}.{})",
                    tag, tbl_name, idx_name
                );
            }
            if let Some((idx_name, _, _)) =
                try_match_fts_index(w, entry, from.effective_name(), params)
            {
                let is_partial = entry
                    .json_indexes
                    .read()
                    .unwrap()
                    .get(&idx_name)
                    .map_or(false, |i| i.predicate.is_some());
                let tag = if is_partial { "Partial " } else { "" };
                return format!("{}FTS Inverted IndexScan({}.{})", tag, tbl_name, idx_name);
            }
        }
        format!("MVCC Leaf Scan({})", tbl_name)
    }

    // ========================================================================
    // SELECT Execution Engine (Fast-Path PK, JSON Indexes, Pushdown, Hash Join, Aggregates)
    // ========================================================================

    /// Fast Path B: Top-K BM25 Full-Text Search directly on the packed positional FTS inverted index!
    fn try_exec_fts_topk_fastpath(
        &self,
        sel: &SelectStmt,
        from_ref: &TableRef,
        params: &[Value],
        snap: &Snapshot,
    ) -> Result<Option<QueryResult>> {
        if !sel.joins.is_empty()
            || !sel.group_by.is_empty()
            || sel.distinct
            || sel.having.is_some()
            || has_aggregates(&sel.projection)
            || window::has_window_functions(&sel.projection)
            || sel.order_by.len() != 1
            || !sel.order_by[0].desc
            || sel.order_by[0].nulls_first == Some(true)
        {
            return Ok(None);
        }
        let Some(limit) = sel.limit else {
            return Ok(None);
        };
        let TableFactor::Table { name: tbl_name, .. } = from_ref else {
            return Ok(None);
        };
        let Some(w) = &sel.where_clause else {
            return Ok(None);
        };
        let Some(tid) = self.table_id(tbl_name) else {
            return Ok(None);
        };
        let entry = self.get_table(tid)?;
        let alias = from_ref.effective_name();
        let Some((idx_name, fts_q, has_extra)) = try_match_fts_index(w, &entry, alias, params)
        else {
            return Ok(None);
        };
        if has_extra {
            return Ok(None);
        }

        // Verify ORDER BY is `fts_rank(col, q)` or `bm25(col, q)` (matching the indexed column)
        let idx_opt = entry.json_indexes.read().unwrap().get(&idx_name).cloned();
        let Some(idx) = idx_opt else {
            return Ok(None);
        };
        let indexed_col = &entry.schema.columns[idx.json_col_idx].name;
        let ob_is_fts_rank = match &sel.order_by[0].expr {
            Expr::Function { name, args, .. }
                if (name.eq_ignore_ascii_case("fts_rank") || name.eq_ignore_ascii_case("bm25"))
                    && args.len() == 2 =>
            {
                matches_col(&args[0], alias, indexed_col)
                    && eval_const_str(&args[1], params).as_deref() == Some(fts_q.as_str())
            }
            _ => false,
        };
        if !ob_is_fts_rank {
            return Ok(None);
        }

        let settled = self.settled_indexes(snap);
        let mut scored: Vec<(i64, f64)> = Vec::new();
        let candidates = self.index_candidates(&entry, &idx, |keys| {
            let hits = keys.lookup_fts(&fts_q)?.0;
            let pks = hits.iter().map(|&(pk, _)| pk).collect();
            if matches!(keys, IndexKeys::Current(_)) {
                scored = hits;
            }
            Ok(pks)
        })?;
        if !candidates.changed.is_empty() {
            return Ok(None); // The index may miss or misjudge rows: rank them all.
        }
        let all_visible = settled.is_some() && self.settled_indexes(snap) == settled;
        let offset = sel.offset.unwrap_or(0);
        let need = offset.saturating_add(limit);
        let cmp_score = |a: &(i64, f64), b: &(i64, f64)| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        };
        if scored.len() > need && need > 0 {
            scored.select_nth_unstable_by(need - 1, cmp_score);
            scored.truncate(need);
        }
        scored.sort_unstable_by(cmp_score);

        // Index-only fast path if selecting ONLY the primary key column and all entries are visible!
        let pk_name = &entry.schema.columns[entry.schema.primary_key_col].name;
        if sel.projection.len() == 1 && all_visible {
            if let SelectItem::Expr {
                expr,
                alias: col_alias,
            } = &sel.projection[0]
            {
                if matches_col(expr, alias, pk_name) {
                    let out_col = col_alias.clone().unwrap_or_else(|| pk_name.clone());
                    let rows = scored
                        .into_iter()
                        .skip(offset)
                        .take(limit)
                        .map(|(pk, _)| vec![Value::Int64(pk)])
                        .collect();
                    return Ok(Some(QueryResult {
                        columns: vec![out_col],
                        rows,
                        rows_affected: 0,
                    }));
                }
            }
        }

        // General Top-K: fetch ONLY the top `limit` rows from the base table!
        let layout = RowLayout::from_schema(alias, &entry.schema);
        let mut top_rows = Vec::with_capacity(limit);
        for (pk, _) in scored.into_iter().skip(offset).take(limit) {
            let Some(row) = self.get_row_i64_at_snapshot(tid, pk, snap)? else {
                return Ok(None); // Not visible, but it may have displaced a row that is.
            };
            top_rows.push(row);
        }
        let empty_ctes = HashMap::new();
        let (cols, rows) =
            self.exec_projection_with_subqueries(sel, &layout, &top_rows, params, snap, &empty_ctes)?;
        Ok(Some(QueryResult {
            columns: cols,
            rows,
            rows_affected: 0,
        }))
    }

    fn exec_select(&self, sel: &SelectStmt, params: &[Value]) -> Result<QueryResult> {
        let snap = self.txn_mgr.read_snapshot();
        self.exec_select_at_snapshot(sel, params, &snap)
    }

    pub(crate) fn exec_select_at_snapshot(
        &self,
        sel: &SelectStmt,
        params: &[Value],
        snap: &Snapshot,
    ) -> Result<QueryResult> {
        if let Some(result) = self.try_exec_index_select(sel, params, snap)? {
            return Ok(result);
        }
        let empty_ctes = HashMap::new();
        self.exec_select_with_ctes(sel, params, snap, &empty_ctes)
    }

    /// Full SQL SELECT executor supporting CTEs (`WITH`), Derived Tables, `LATERAL` JSONB TVFs,
    /// `IN`/`EXISTS`/Scalar Subqueries, `UNION`/`INTERSECT`/`EXCEPT`, and `COUNT(DISTINCT)`.
    pub(crate) fn exec_select_with_ctes(
        &self,
        sel: &SelectStmt,
        params: &[Value],
        snap: &Snapshot,
        outer_ctes: &HashMap<String, QueryResult>,
    ) -> Result<QueryResult> {
        // 1. Materialize any CTEs (`WITH [RECURSIVE] ...`) sequentially so later CTEs can reference earlier ones!
        let mut ctes = outer_ctes.clone();
        for cte in &sel.ctes {
            let mut res = if cte.recursive {
                if let Some(ref sop) = cte.query.set_op {
                    let mut base_stmt = cte.query.clone();
                    base_stmt.set_op = None;
                    let mut base_res =
                        self.exec_select_with_ctes(&base_stmt, params, snap, &ctes)?;
                    if let Some(ref col_aliases) = cte.columns {
                        for (i, ca) in col_aliases.iter().enumerate() {
                            if i < base_res.columns.len() {
                                base_res.columns[i] = ca.clone();
                            }
                        }
                    }
                    let cols = base_res.columns.clone();
                    let mut all_rows = base_res.rows.clone();
                    let mut seen: HashSet<HashKey> = HashSet::new();
                    if !sop.all {
                        all_rows.retain(|r| {
                            seen.insert(HashKey::Tuple(
                                r.iter().map(HashKey::from_value).collect(),
                            ))
                        });
                    }
                    let mut working_rows = all_rows.clone();
                    let cte_key = cte.name.to_ascii_lowercase();
                    for _iter in 0..10_000 {
                        if working_rows.is_empty() {
                            break;
                        }
                        let mut step_ctes = ctes.clone();
                        step_ctes.insert(
                            cte_key.clone(),
                            QueryResult {
                                columns: cols.clone(),
                                rows: working_rows,
                                rows_affected: 0,
                            },
                        );
                        let step_res =
                            self.exec_select_with_ctes(&sop.right, params, snap, &step_ctes)?;
                        let mut next_working = Vec::new();
                        for r in step_res.rows {
                            if sop.all
                                || seen.insert(HashKey::Tuple(
                                    r.iter().map(HashKey::from_value).collect(),
                                ))
                            {
                                all_rows.push(r.clone());
                                next_working.push(r);
                            }
                        }
                        working_rows = next_working;
                    }
                    QueryResult {
                        columns: cols,
                        rows: all_rows,
                        rows_affected: 0,
                    }
                } else {
                    self.exec_select_with_ctes(&cte.query, params, snap, &ctes)?
                }
            } else {
                self.exec_select_with_ctes(&cte.query, params, snap, &ctes)?
            };
            if let Some(ref col_aliases) = cte.columns {
                for (i, ca) in col_aliases.iter().enumerate() {
                    if i < res.columns.len() {
                        res.columns[i] = ca.clone();
                    }
                }
            }
            ctes.insert(cte.name.to_ascii_lowercase(), res);
        }

        // 2. Projection-only query without FROM (e.g. `SELECT 1 + 2, jsonb('{"a":1}') ->> 'a'`)
        let mut source_for_order: Option<(RowLayout, Vec<Vec<Value>>)> = None;
        let (out_cols, mut out_rows) = if let Some(from_ref) = &sel.from {
            // Fast Path A: Zero-allocation Pipelined Streaming Star-Join + Hash-Aggregate (HyPer/DuckDB style)!
            if ctes.is_empty() && sel.set_op.is_none() {
                if let Some(fast_res) =
                    pipeline::try_exec_pipelined_star_join_agg(self, sel, params, snap)?
                {
                    return Ok(fast_res);
                }
                // Fast Path B: FTS Top-K BM25 Ranked Search (fetches ONLY the top K rows instead of all matches!)
                if let Some(fts_res) = self.try_exec_fts_topk_fastpath(sel, from_ref, params, snap)? {
                    return Ok(fts_res);
                }
                // Fast Path C: Zero-materialization streaming single-table aggregates & GROUP BY!
                if let Some(agg_res) =
                    stream::try_exec_streaming_single_table_agg(self, sel, params, snap)?
                {
                    return Ok(agg_res);
                }
                // Fast Path D: Streaming LIMIT/OFFSET early-stop (avoids scanning & buffering full table!)
                if let Some(lim_res) =
                    stream::try_exec_streaming_limit_select(self, sel, params, snap)?
                {
                    return Ok(lim_res);
                }
                // Fast Path E: Bounded O(K) zero-alloc Top-K streaming (`ORDER BY ... LIMIT K`)!
                if let Some(topk_res) =
                    stream::try_exec_streaming_topk_select(self, sel, params, snap)?
                {
                    return Ok(topk_res);
                }
                // Fast Path F: Bounded-RAM k-way external merge-sort + late materialization!
                if let Some(ext_res) =
                    stream::try_exec_external_sort_single_table(self, sel, params, snap)?
                {
                    return Ok(ext_res);
                }
            }

            // Split WHERE conjuncts for Predicate Pushdown onto individual tables BEFORE joining!
            let mut all_where_conjuncts: Vec<Expr> = Vec::new();
            if let Some(w) = &sel.where_clause {
                let mut refs = Vec::new();
                flatten_and(w, &mut refs);
                all_where_conjuncts.extend(refs.into_iter().cloned());
            }

            // Load left-most FROM TableFactor (real table, CTE, derived subquery, or JSON TVF)
            let (mut cur_layout, mut cur_rows, mut remaining_where) = self.load_table_factor(
                from_ref,
                all_where_conjuncts,
                params,
                snap,
                &ctes,
            )?;

            // Execute JOIN pipeline (LATERAL JSON TVF, INLJ for selective left -> PK right, or Bloom Hash Join!)
            let mut streaming_cross_agg: Option<(Vec<String>, Vec<Vec<Value>>)> = None;
            for join in &sel.joins {
                // LATERAL or JSON Table-Valued Function JOIN (`jsonb_each`, `jsonb_array_elements`, ...)
                if let TableFactor::TableFunction {
                    name, args, alias, ..
                } = &join.right
                {
                    let tvf_alias = alias.as_deref().unwrap_or(name);
                    let (next_layout, next_rows) = execute_lateral_tvf_join(
                        join.join_type,
                        &cur_layout,
                        cur_rows,
                        name,
                        args,
                        tvf_alias,
                        join.on.as_ref(),
                        params,
                        &self.json_dict,
                    )?;
                    cur_layout = next_layout;
                    cur_rows = next_rows;
                    continue;
                }

                // Index Nested Loop Join (INLJ) Fast-Path when joining a selective left against a real table's PK!
                if let TableFactor::Table { name: r_name, .. } = &join.right {
                    if !ctes.contains_key(&r_name.to_ascii_lowercase()) && cur_rows.len() <= 4000 {
                        if let Some(r_tid) = self.table_id(r_name) {
                            let r_entry = self.get_table(r_tid)?;
                            let r_layout =
                                RowLayout::from_schema(join.right.effective_name(), &r_entry.schema);
                            if matches!(
                                join.join_type,
                                dovetail_sql::JoinType::Inner | dovetail_sql::JoinType::Left
                            ) {
                                if let Some(on_e) = &join.on {
                                    if let Some(left_fk_col) =
                                        try_match_pk_inlj(on_e, &cur_layout, &r_layout, &r_entry)
                                    {
                                        let r_pushed = if join.join_type
                                            == dovetail_sql::JoinType::Inner
                                        {
                                            let (pushed, rest) = partition_pushdown_predicates(
                                                remaining_where,
                                                &r_layout,
                                                params,
                                            );
                                            remaining_where = rest;
                                            pushed
                                        } else {
                                            None
                                        };
                                        let r_filter_bound = match &r_pushed {
                                            Some(w) => Some(bind_expr_with_subqueries(
                                                self, w, &r_layout, params, snap, &ctes,
                                            )?),
                                            None => None,
                                        };
                                        let out_layout = cur_layout.concat(&r_layout);
                                        let left_w = cur_layout.columns.len();
                                        let right_w = r_layout.columns.len();
                                        let mut joined = Vec::with_capacity(cur_rows.len());

                                        for lrow in &cur_rows {
                                            let mut matched = false;
                                            if let Value::Int64(pk) = lrow[left_fk_col] {
                                                if let Some(rrow) = self
                                                    .get_row_i64_at_snapshot(r_tid, pk, snap)?
                                                {
                                                    let pass = match &r_filter_bound {
                                                        Some(bf) => is_truthy(&eval_bound(
                                                            bf,
                                                            &rrow,
                                                            &self.json_dict,
                                                        )?),
                                                        None => true,
                                                    };
                                                    if pass {
                                                        let mut combined =
                                                            Vec::with_capacity(left_w + right_w);
                                                        combined.extend(lrow.iter().cloned());
                                                        combined.extend(rrow);
                                                        joined.push(combined);
                                                        matched = true;
                                                    }
                                                }
                                            }
                                            if !matched
                                                && join.join_type == dovetail_sql::JoinType::Left
                                            {
                                                let mut combined =
                                                    Vec::with_capacity(left_w + right_w);
                                                combined.extend(lrow.iter().cloned());
                                                combined.resize(left_w + right_w, Value::Null);
                                                joined.push(combined);
                                            }
                                        }

                                        cur_layout = out_layout;
                                        cur_rows = joined;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }

                // General JOIN right side: load table, CTE, or derived subquery (with pushdown for INNER/CROSS)
                let push_candidates = if matches!(
                    join.join_type,
                    dovetail_sql::JoinType::Inner | dovetail_sql::JoinType::Cross
                ) {
                    std::mem::take(&mut remaining_where)
                } else {
                    Vec::new()
                };

                let (r_layout, r_rows, unpushed) = self.load_table_factor(
                    &join.right,
                    push_candidates,
                    params,
                    snap,
                    &ctes,
                )?;
                remaining_where.extend(unpushed);

                // Streaming CROSS JOIN + GROUP BY fast path: avoids O(N*M) RAM explosion
                // (e.g. 5000 x 5000 = 25M rows -> <1 MiB RAM instead of 3.6 GiB!) and checks cancellation.
                let is_agg_query = !sel.group_by.is_empty()
                    || sel.grouping_sets.is_some()
                    || has_aggregates(&sel.projection);
                if sel.joins.len() == 1
                    && join.join_type == dovetail_sql::JoinType::Cross
                    && join.on.is_none()
                    && is_agg_query
                    && sel.grouping_sets.is_none()
                    && remaining_where.is_empty()
                    && std::env::var_os("DOVETAIL_DISABLE_STREAMING_CROSS_JOIN").is_none()
                {
                    let out_layout = cur_layout.concat(&r_layout);
                    streaming_cross_agg = Some(self.exec_streaming_cross_join_aggregate(
                        sel,
                        &out_layout,
                        &cur_rows,
                        &r_rows,
                        params,
                    )?);
                    break;
                }

                let (next_layout, next_rows) = self.apply_join_clause(
                    join,
                    cur_layout,
                    cur_rows,
                    r_layout,
                    r_rows,
                    params,
                )?;
                cur_layout = next_layout;
                cur_rows = next_rows;
            }

            // Apply residual WHERE predicates (including IN (SELECT ...), EXISTS, correlated EXISTS, scalar subqueries!)
            if !remaining_where.is_empty() {
                let combined_where = combine_and(remaining_where).unwrap();
                if has_correlated_subquery(&combined_where, &cur_layout) {
                    let mut filtered = Vec::with_capacity(cur_rows.len());
                    for row in cur_rows {
                        let v = eval_expr_with_correlated_subqueries(
                            self,
                            &combined_where,
                            &cur_layout,
                            &row,
                            params,
                            snap,
                            &ctes,
                        )?;
                        if is_truthy(&v) {
                            filtered.push(row);
                        }
                    }
                    cur_rows = filtered;
                } else {
                    let bound_w = bind_expr_with_subqueries(
                        self,
                        &combined_where,
                        &cur_layout,
                        params,
                        snap,
                        &ctes,
                    )?;
                    let mut filtered = Vec::with_capacity(cur_rows.len());
                    for row in cur_rows {
                        if is_truthy(&eval_bound(&bound_w, &row, &self.json_dict)?) {
                            filtered.push(row);
                        }
                    }
                    cur_rows = filtered;
                }
            }

            // Aggregation / GROUP BY (incl. ROLLUP/CUBE/GROUPING SETS) vs Window Functions vs Normal Projection
            let is_agg = !sel.group_by.is_empty()
                || sel.grouping_sets.is_some()
                || has_aggregates(&sel.projection);
            let proj_res = if let Some(res) = streaming_cross_agg {
                res
            } else if is_agg {
                self.exec_hash_aggregate(sel, &cur_layout, &cur_rows, params)?
            } else if window::has_window_functions(&sel.projection) {
                window::exec_window_projection(self, sel, &cur_layout, &cur_rows, params)?
            } else {
                self.exec_projection_with_subqueries(sel, &cur_layout, &cur_rows, params, snap, &ctes)?
            };
            if !is_agg && !sel.distinct && sel.set_op.is_none() && !sel.order_by.is_empty() {
                source_for_order = Some((cur_layout, cur_rows));
            }
            proj_res
        } else {
            let empty_layout = RowLayout {
                columns: Vec::new(),
            };
            let mut cols = Vec::new();
            let mut vals = Vec::new();
            for item in &sel.projection {
                if let SelectItem::Expr { expr, alias } = item {
                    let b = bind_expr_with_subqueries(
                        self,
                        expr,
                        &empty_layout,
                        params,
                        snap,
                        &ctes,
                    )?;
                    cols.push(alias.clone().unwrap_or_else(|| expr_default_name(expr)));
                    vals.push(eval_bound(&b, &[], &self.json_dict)?);
                }
            }
            (cols, vec![vals])
        };

        // DISTINCT
        if sel.distinct {
            let mut seen: HashSet<HashKey> = HashSet::with_capacity(out_rows.len());
            out_rows.retain(|r| {
                let k = HashKey::Tuple(r.iter().map(HashKey::from_value).collect());
                seen.insert(k)
            });
        }

        // Set Operations: UNION [ALL], INTERSECT [ALL], EXCEPT [ALL]
        if let Some(ref sop) = sel.set_op {
            let right_res = self.exec_select_with_ctes(&sop.right, params, snap, &ctes)?;
            if !out_cols.is_empty()
                && !right_res.columns.is_empty()
                && out_cols.len() != right_res.columns.len()
            {
                return Err(DovetailError::InvalidArgument(format!(
                    "Set operation column count mismatch: {} vs {}",
                    out_cols.len(),
                    right_res.columns.len()
                )));
            }
            match sop.op {
                SetOpKind::Union => {
                    out_rows.extend(right_res.rows);
                    if !sop.all {
                        let mut seen = HashSet::with_capacity(out_rows.len());
                        out_rows.retain(|r| {
                            seen.insert(HashKey::Tuple(
                                r.iter().map(HashKey::from_value).collect(),
                            ))
                        });
                    }
                }
                SetOpKind::Intersect => {
                    let right_set: HashSet<HashKey> = right_res
                        .rows
                        .iter()
                        .map(|r| HashKey::Tuple(r.iter().map(HashKey::from_value).collect()))
                        .collect();
                    let mut seen = HashSet::new();
                    out_rows.retain(|r| {
                        let k = HashKey::Tuple(r.iter().map(HashKey::from_value).collect());
                        if !right_set.contains(&k) {
                            return false;
                        }
                        if sop.all {
                            true
                        } else {
                            seen.insert(k)
                        }
                    });
                }
                SetOpKind::Except => {
                    let right_set: HashSet<HashKey> = right_res
                        .rows
                        .iter()
                        .map(|r| HashKey::Tuple(r.iter().map(HashKey::from_value).collect()))
                        .collect();
                    let mut seen = HashSet::new();
                    out_rows.retain(|r| {
                        let k = HashKey::Tuple(r.iter().map(HashKey::from_value).collect());
                        if right_set.contains(&k) {
                            return false;
                        }
                        if sop.all {
                            true
                        } else {
                            seen.insert(k)
                        }
                    });
                }
            }
        }

        // ORDER BY (supports projected aliases, ordinal positions, AND non-projected source columns!)
        let orig_col_len = out_cols.len();
        if !sel.order_by.is_empty() {
            let mut sort_specs: Vec<(usize, bool, Option<bool>)> =
                Vec::with_capacity(sel.order_by.len());
            for ob in &sel.order_by {
                let maybe_idx = match &ob.expr {
                    Expr::Column { table: None, name } => out_cols
                        .iter()
                        .position(|c| c.eq_ignore_ascii_case(name)),
                    Expr::Column {
                        table: Some(_),
                        name,
                    } => out_cols
                        .iter()
                        .position(|c| c.eq_ignore_ascii_case(name)),
                    Expr::Literal(Literal::Int(pos)) if *pos >= 1 => Some((*pos as usize) - 1),
                    other => {
                        let name = expr_default_name(other);
                        out_cols
                            .iter()
                            .position(|c| c.eq_ignore_ascii_case(&name))
                    }
                };
                let idx = if let Some(i) = maybe_idx {
                    i
                } else if let Some((ref src_layout, ref src_rows)) = source_for_order {
                    if src_rows.len() == out_rows.len() {
                        let bound = bind_expr(&ob.expr, src_layout, params)?;
                        let extra_idx = out_rows.first().map_or(orig_col_len, |r| r.len());
                        for (out_r, src_r) in out_rows.iter_mut().zip(src_rows.iter()) {
                            out_r.push(eval_bound(&bound, src_r, &self.json_dict)?);
                        }
                        extra_idx
                    } else {
                        return Err(DovetailError::InvalidArgument(format!(
                            "ORDER BY expression {:?} must appear in SELECT projection",
                            ob.expr
                        )));
                    }
                } else {
                    return Err(DovetailError::InvalidArgument(format!(
                        "ORDER BY expression {:?} must appear in SELECT projection",
                        ob.expr
                    )));
                };
                sort_specs.push((idx, ob.desc, ob.nulls_first));
            }
            out_rows.sort_by(|a, b| {
                for &(idx, desc, nulls_first) in &sort_specs {
                    let ord = compare_order_by_values(&a[idx], &b[idx], desc, nulls_first);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
            for r in &mut out_rows {
                r.truncate(orig_col_len);
            }
        }

        // PostgreSQL `DISTINCT ON (expr1, ...)`: keeps ONLY the first row per distinct key AFTER ORDER BY!
        if !sel.distinct_on.is_empty() {
            let out_layout = RowLayout {
                columns: out_cols
                    .iter()
                    .map(|c| (String::new(), c.clone()))
                    .collect(),
            };
            let mut bound_on = Vec::with_capacity(sel.distinct_on.len());
            for de in &sel.distinct_on {
                // Strip any table qualifier if resolving against projected output columns
                let de_norm = match de {
                    Expr::Column { table: Some(_), name } => Expr::Column {
                        table: None,
                        name: name.clone(),
                    },
                    other => other.clone(),
                };
                bound_on.push(bind_expr(&de_norm, &out_layout, params)?);
            }
            let mut seen: HashSet<HashKey> = HashSet::with_capacity(out_rows.len());
            let mut kept = Vec::with_capacity(out_rows.len());
            for row in out_rows {
                let key = if bound_on.len() == 1 {
                    HashKey::from_value(&eval_bound(&bound_on[0], &row, &self.json_dict)?)
                } else {
                    let mut parts = Vec::with_capacity(bound_on.len());
                    for bo in &bound_on {
                        parts.push(HashKey::from_value(&eval_bound(bo, &row, &self.json_dict)?));
                    }
                    HashKey::Tuple(parts)
                };
                if seen.insert(key) {
                    kept.push(row);
                }
            }
            out_rows = kept;
        }

        // OFFSET & LIMIT
        if let Some(off) = sel.offset {
            if off >= out_rows.len() {
                out_rows.clear();
            } else {
                out_rows.drain(0..off);
            }
        }
        if let Some(lim) = sel.limit {
            out_rows.truncate(lim);
        }

        Ok(QueryResult {
            columns: out_cols,
            rows: out_rows,
            rows_affected: 0,
        })
    }

    /// Loads any `TableFactor` (physical table, CTE, derived subquery, or standalone JSON TVF)
    /// and pushes down single-table non-subquery predicates when possible.
    pub(crate) fn load_table_factor(
        &self,
        factor: &TableFactor,
        where_conjuncts: Vec<Expr>,
        params: &[Value],
        snap: &Snapshot,
        ctes: &HashMap<String, QueryResult>,
    ) -> Result<(RowLayout, Vec<Vec<Value>>, Vec<Expr>)> {
        match factor {
            TableFactor::Table { name, .. } => {
                let alias = factor.effective_name();
                if let Some(cte_res) = ctes.get(&name.to_ascii_lowercase()) {
                    let layout = RowLayout {
                        columns: cte_res
                            .columns
                            .iter()
                            .map(|c| (alias.to_owned(), c.clone()))
                            .collect(),
                    };
                    let (pushed, rest) =
                        partition_pushdown_predicates(where_conjuncts, &layout, params);
                    let mut rows = cte_res.rows.clone();
                    if let Some(pw) = pushed {
                        let b = bind_expr(&pw, &layout, params)?;
                        crate::exec::expr::retain_matching(&mut rows, &b, &self.json_dict)?;
                    }
                    return Ok((layout, rows, rest));
                }

                if let Some(view_stmt) = self.get_view(name) {
                    let view_res = self.exec_select_with_ctes(&view_stmt, params, snap, ctes)?;
                    let layout = RowLayout {
                        columns: view_res
                            .columns
                            .iter()
                            .map(|c| (alias.to_owned(), c.clone()))
                            .collect(),
                    };
                    let (pushed, rest) =
                        partition_pushdown_predicates(where_conjuncts, &layout, params);
                    let mut rows = view_res.rows;
                    if let Some(pw) = pushed {
                        let b = bind_expr(&pw, &layout, params)?;
                        crate::exec::expr::retain_matching(&mut rows, &b, &self.json_dict)?;
                    }
                    return Ok((layout, rows, rest));
                }

                if let Some((mut sys_layout, mut sys_rows)) = self.query_system_catalog(name) {
                    for (ta, _) in &mut sys_layout.columns {
                        *ta = alias.to_owned();
                    }
                    let (pushed, rest) =
                        partition_pushdown_predicates(where_conjuncts, &sys_layout, params);
                    if let Some(pw) = pushed {
                        let b = bind_expr(&pw, &sys_layout, params)?;
                        // Clients ask the catalog for functions that do not exist here; such rows are left out.
                        sys_rows.retain(|r| {
                            matches!(eval_bound(&b, r, &self.json_dict), Ok(v) if is_truthy(&v))
                        });
                    }
                    return Ok((sys_layout, sys_rows, rest));
                }

                let tid = self.table_id(name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Table '{}' not found", name))
                })?;
                let entry = self.get_table(tid)?;
                let layout = RowLayout::from_schema(alias, &entry.schema);
                let (pushed, rest) =
                    partition_pushdown_predicates(where_conjuncts, &layout, params);
                let rows = self.scan_table_rows_with_filter(
                    tid,
                    &entry,
                    &layout,
                    pushed.as_ref(),
                    params,
                    snap,
                )?;
                Ok((layout, rows, rest))
            }
            TableFactor::Subquery { query, alias } => {
                let res = self.exec_select_with_ctes(query, params, snap, ctes)?;
                let layout = RowLayout {
                    columns: res
                        .columns
                        .iter()
                        .map(|c| (alias.clone(), c.clone()))
                        .collect(),
                };
                let (pushed, rest) =
                    partition_pushdown_predicates(where_conjuncts, &layout, params);
                let mut rows = res.rows;
                if let Some(pw) = pushed {
                    let b = bind_expr(&pw, &layout, params)?;
                    crate::exec::expr::retain_matching(&mut rows, &b, &self.json_dict)?;
                }
                Ok((layout, rows, rest))
            }
            TableFactor::TableFunction {
                name, args, alias, ..
            } => {
                let (cols, mut rows) =
                    if name == "pg_get_keywords" || name == "pg_catalog.pg_get_keywords" {
                        (
                            vec![
                                "word".into(),
                                "catcode".into(),
                                "catdesc".into(),
                                "barelabel".into(),
                                "baredesc".into(),
                            ],
                            Vec::new(),
                        )
                    } else {
                        if args.len() != 1 {
                            return Err(DovetailError::InvalidArgument(format!(
                                "Table-valued function '{}' expects 1 argument",
                                name
                            )));
                        }
                        let empty_layout = RowLayout {
                            columns: Vec::new(),
                        };
                        let bound_arg = bind_expr_with_subqueries(
                            self,
                            &args[0],
                            &empty_layout,
                            params,
                            snap,
                            ctes,
                        )?;
                        let arg_val = eval_bound(&bound_arg, &[], &self.json_dict)?;
                        eval_json_tvf(name, &arg_val, &self.json_dict)?
                    };
                let eff_alias = alias.as_deref().unwrap_or(name);
                let layout = RowLayout {
                    columns: cols
                        .into_iter()
                        .map(|c| (eff_alias.to_owned(), c))
                        .collect(),
                };
                let (pushed, rest) =
                    partition_pushdown_predicates(where_conjuncts, &layout, params);
                if let Some(pw) = pushed {
                    let b = bind_expr(&pw, &layout, params)?;
                    crate::exec::expr::retain_matching(&mut rows, &b, &self.json_dict)?;
                }
                Ok((layout, rows, rest))
            }
        }
    }

    fn exec_projection_with_subqueries(
        &self,
        sel: &SelectStmt,
        layout: &RowLayout,
        rows: &[Vec<Value>],
        params: &[Value],
        snap: &Snapshot,
        ctes: &HashMap<String, QueryResult>,
    ) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        enum ProjItem<'a> {
            Bound(BoundExpr),
            Correlated(&'a Expr),
        }
        let mut out_cols = Vec::new();
        let mut bound_projs: Vec<ProjItem<'_>> = Vec::new();

        for item in &sel.projection {
            match item {
                SelectItem::Wildcard => {
                    for (idx, (ta, cname)) in layout.columns.iter().enumerate() {
                        if ta.starts_with('\0') {
                            continue;
                        }
                        out_cols.push(cname.clone());
                        bound_projs.push(ProjItem::Bound(BoundExpr::Column(idx)));
                    }
                }
                SelectItem::QualifiedWildcard(tbl) => {
                    for (idx, (ta, cname)) in layout.columns.iter().enumerate() {
                        if ta.eq_ignore_ascii_case(tbl) {
                            out_cols.push(cname.clone());
                            bound_projs.push(ProjItem::Bound(BoundExpr::Column(idx)));
                        }
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    out_cols.push(alias.clone().unwrap_or_else(|| expr_default_name(expr)));
                    if has_correlated_subquery(expr, layout) {
                        bound_projs.push(ProjItem::Correlated(expr));
                    } else {
                        bound_projs.push(ProjItem::Bound(bind_expr_with_subqueries(
                            self, expr, layout, params, snap, ctes,
                        )?));
                    }
                }
            }
        }

        let mut out_rows = Vec::with_capacity(rows.len());
        for (row_idx, row) in rows.iter().enumerate() {
            if (row_idx & 1023) == 0 {
                dovetail_common::check_query_canceled()?;
            }
            let mut projected = Vec::with_capacity(bound_projs.len());
            for bp in &bound_projs {
                let val = match bp {
                    ProjItem::Bound(b) => eval_bound(b, row, &self.json_dict)?,
                    ProjItem::Correlated(e) => eval_expr_with_correlated_subqueries(
                        self, e, layout, row, params, snap, ctes,
                    )?,
                };
                projected.push(val);
            }
            out_rows.push(projected);
        }
        Ok((out_cols, out_rows))
    }

    /// Scans a table returning `(real_btree_pk_i64, row_values)` pairs — works identically for both
    /// standard i64-PK tables AND `synthetic_pk` (composite PK / TEXT PK / CTAS) tables!
    pub(crate) fn scan_table_rows_with_pk_and_filter(
        &self,
        tid: TableId,
        entry: &TableEntry,
        layout: &RowLayout,
        where_expr: Option<&Expr>,
        params: &[Value],
        snap: &Snapshot,
    ) -> Result<Vec<(i64, Vec<Value>)>> {
        Ok(self.find_matching_rows(tid, entry, layout, where_expr, params, snap)?.collect())
    }

    /// Like `scan_table_rows_with_pk_and_filter`, but decodes the rows one at a time as they are used.
    /// Statements that change many rows need much less memory this way.
    pub(crate) fn find_matching_rows(
        &self,
        tid: TableId,
        entry: &TableEntry,
        layout: &RowLayout,
        where_expr: Option<&Expr>,
        params: &[Value],
        snap: &Snapshot,
    ) -> Result<MatchedRows> {
        let alias = layout
            .columns
            .first()
            .map(|(a, _)| a.as_str())
            .unwrap_or(&entry.schema.name);

        if let Some(w) = where_expr {
            if let Some(pk) = try_extract_pk_eq(w, entry, alias, params) {
                let bound = bind_expr(w, layout, params)?;
                if let Some(row) = self.get_row_i64_at_snapshot(tid, pk, snap)? {
                    if is_truthy(&eval_bound(&bound, &row, &self.json_dict)?) {
                        return Ok(vec![(pk, row)].into());
                    }
                }
                return Ok(Vec::new().into());
            }
            if let Some(pks) = try_extract_pk_in(w, entry, alias, params) {
                let bound = bind_expr(w, layout, params)?;
                let mut rows = Vec::new();
                for pk in pks {
                    if let Some(row) = self.get_row_i64_at_snapshot(tid, pk, snap)? {
                        if is_truthy(&eval_bound(&bound, &row, &self.json_dict)?) {
                            rows.push((pk, row));
                        }
                    }
                }
                return Ok(rows.into());
            }
        }

        let pk_range = where_expr.and_then(|w| try_extract_pk_range(w, entry, alias, params));
        let (start_k, end_k, skip_filter) = match pk_range {
            Some((s, e, exact)) => (s, e, exact),
            None => (None, None, false),
        };

        let bound_filter = if skip_filter {
            None
        } else {
            match where_expr {
                Some(w) => Some(bind_expr(w, layout, params)?),
                None => None,
            }
        };
        let vis = self.txn_mgr.visibility_guard();
        let schema = &entry.schema;
        let mut out = EncodedRows::new(entry.schema.clone());
        let passes = |view: &RowView<'_>| match &bound_filter {
            Some(bf) => Ok(is_truthy(&eval_bound(bf, &view.decode_all(), &self.json_dict)?)),
            None => Ok::<bool, DovetailError>(true),
        };
        let mut fallback_keys: Vec<Vec<u8>> = Vec::new();
        let mut failed = None;

        entry.tree.scan_range(
            start_k.as_ref().map(|k| k.as_slice()),
            end_k.as_ref().map(|k| k.as_slice()),
            |k, bytes| {
                if k.len() == 8 {
                    if let Ok(view) = RowView::new(bytes, schema) {
                        if vis.is_visible(view.xmin(), view.xmax(), snap) {
                            match passes(&view) {
                                Ok(true) => out.push(k.try_into().unwrap(), bytes),
                                Ok(false) => {}
                                Err(e) => {
                                    failed = Some(e);
                                    return false;
                                }
                            }
                        } else if vis.may_have_older_version(view.xmin(), snap) {
                            fallback_keys.push(k.to_vec());
                        }
                    }
                }
                true
            },
        )?;
        drop(vis);
        if let Some(e) = failed {
            return Err(e);
        }

        for k in fallback_keys {
            if k.len() == 8 {
                if let Some(old_bytes) =
                    self.find_older_version(&entry, &k, snap)?
                {
                    if let Ok(view) = RowView::new(&old_bytes, schema) {
                        if passes(&view)? {
                            out.push(k.as_slice().try_into().unwrap(), &old_bytes);
                        }
                    }
                }
            }
        }
        Ok(MatchedRows::Encoded(out))
    }

    /// Rows that satisfy `filter` at `snap`, found through an index `lookup`.
    fn fetch_index_rows(
        &self,
        entry: &TableEntry,
        index: &JsonIndex,
        filter: &BoundExpr,
        snap: &Snapshot,
        lookup: impl FnMut(IndexKeys<'_>) -> Result<Vec<i64>>,
    ) -> Result<Vec<Vec<Value>>> {
        let pks = self.unchecked_candidates(entry, index, snap, lookup)?;
        let candidates = crate::IndexCandidates { pks, changed: HashSet::new() };
        self.fetch_candidates(entry, filter, snap, true, candidates)
    }

    /// Loads candidates and applies `filter` to all of them, or only to those the index may be wrong
    /// about if it answers the condition exactly.
    fn fetch_candidates(
        &self,
        entry: &TableEntry,
        filter: &BoundExpr,
        snap: &Snapshot,
        check_all: bool,
        candidates: crate::IndexCandidates,
    ) -> Result<Vec<Vec<Value>>> {
        self.rows_at_snapshot(entry, &candidates.pks, snap, |pk, view| {
            let row = view.decode_all();
            let matches = !(check_all || candidates.changed.contains(&pk))
                || is_truthy(&eval_bound(filter, &row, &self.json_dict)?);
            Ok(matches.then_some(row))
        })
    }

    /// Scans a single table using OLTP PK Fast-Path, Scalar B+Tree Index, JSON Expression Index, GIN Index, or MVCC Leaf Scan!
    pub(crate) fn scan_table_rows_with_filter(
        &self,
        tid: TableId,
        entry: &TableEntry,
        layout: &RowLayout,
        where_expr: Option<&Expr>,
        params: &[Value],
        snap: &Snapshot,
    ) -> Result<Vec<Vec<Value>>> {
        let alias = layout
            .columns
            .first()
            .map(|(a, _)| a.as_str())
            .unwrap_or(&entry.schema.name);

        // 1. OLTP Fast-Path: `WHERE pk = <int>` -> single O(log N) B+Tree lookup!
        if let Some(w) = where_expr {
            if let Some(pk) = try_extract_pk_eq(w, entry, alias, params) {
                let bound = bind_expr(w, layout, params)?;
                if let Some(row) = self.get_row_i64_at_snapshot(tid, pk, snap)? {
                    if is_truthy(&eval_bound(&bound, &row, &self.json_dict)?) {
                        return Ok(vec![row]);
                    }
                }
                return Ok(Vec::new());
            }
            if let Some(pks) = try_extract_pk_in(w, entry, alias, params) {
                let bound = bind_expr(w, layout, params)?;
                let mut rows = Vec::new();
                for pk in pks {
                    if let Some(row) = self.get_row_i64_at_snapshot(tid, pk, snap)? {
                        if is_truthy(&eval_bound(&bound, &row, &self.json_dict)?) {
                            rows.push(row);
                        }
                    }
                }
                return Ok(rows);
            }

            // 1b. Multi-Column Composite B+Tree Index Scan (matches full key or leading prefix)!
            if let Some((idx_name, prefix_vals)) =
                try_match_composite_btree_index(w, entry, alias, params)
            {
                let idx_opt = entry.json_indexes.read().unwrap().get(&idx_name).cloned();
                if let Some(idx) = idx_opt {
                    let bound = bind_expr(w, layout, params)?;
                    return self.fetch_index_rows(entry, &idx, &bound, snap, |keys| {
                        keys.lookup_composite_prefix(&prefix_vals)
                    });
                }
            }

            // 2. General Scalar B+Tree Secondary Index Scan (`=`, `BETWEEN`, `>=`, `<=`, `>`, `<`)!
            if let Some((idx_name, scalar_q)) =
                try_match_scalar_btree_index(w, entry, alias, params)
            {
                let idx_opt = entry.json_indexes.read().unwrap().get(&idx_name).cloned();
                if let Some(idx) = idx_opt {
                    let bound = bind_expr(w, layout, params)?;
                    return self.fetch_index_rows(entry, &idx, &bound, snap, |keys| {
                        let mut pks = match &scalar_q {
                            ScalarIndexQuery::EqStr(s) => keys.lookup_expr_str(s)?,
                            ScalarIndexQuery::EqI64(n) => keys.lookup_expr_i64(*n)?,
                            ScalarIndexQuery::EqBool(b) => keys.lookup_bool(*b)?,
                            ScalarIndexQuery::RangeI64(lo, hi) => keys.range_scan_i64(*lo, *hi)?,
                        };
                        pks.sort_unstable();
                        Ok(pks)
                    });
                }
            }

            // 3. JSON Expression B+Tree Index Scan: `WHERE doc ->> '$.path' = 'val'`!
            if let Some((idx_name, val)) = try_match_json_expr_index(w, entry, alias, params) {
                let idx_opt = entry.json_indexes.read().unwrap().get(&idx_name).cloned();
                if let Some(idx) = idx_opt {
                    let bound = bind_expr(w, layout, params)?;
                    return self.fetch_index_rows(entry, &idx, &bound, snap, |keys| {
                        keys.lookup_expr_str(&val)
                    });
                }
            }

            // 3. JSON GIN Inverted Path Index Scan: `WHERE doc @> '{...}'` or `WHERE doc ? 'key'`!
            // Look up candidate PKs directly from the GIN B+Tree and verify visibility + predicate
            // against the caller's active MVCC `snap` (supporting read-your-own-writes inside txns
            // while avoiding redundant double B+Tree point lookups!).
            if let Some((idx_name, gin_q)) = try_match_json_gin_index(w, entry, alias, params) {
                let idx_opt = entry.json_indexes.read().unwrap().get(&idx_name).cloned();
                if let Some(idx) = idx_opt {
                    let bound = bind_expr(w, layout, params)?;
                    let probe_bytes = match &gin_q {
                        GinQueryKind::Contains(probe) => {
                            dovetail_json::parse_json_to_djb(probe, &self.json_dict)?
                        }
                        GinQueryKind::KeyExists(_) => Vec::new(),
                    };
                    return self.fetch_index_rows(entry, &idx, &bound, snap, |keys| match &gin_q {
                        GinQueryKind::Contains(_) => {
                            let probe = dovetail_json::DjbRef::new(&probe_bytes)?;
                            keys.lookup_gin_contains_candidates(probe)
                        }
                        GinQueryKind::KeyExists(key) => {
                            keys.lookup_gin_key_exists(key, &self.json_dict)
                        }
                    });
                }
            }

            // 4. Full-Text Search (FTS) Inverted B+Tree Index Scan: `WHERE body @@ 'query'` or `fts_match(body, 'query')`!
            if let Some((idx_name, fts_q, has_extra_conjuncts)) =
                try_match_fts_index(w, entry, alias, params)
            {
                let idx_opt = entry.json_indexes.read().unwrap().get(&idx_name).cloned();
                if let Some(idx) = idx_opt {
                    let bound = bind_expr(w, layout, params)?;
                    let mut needs_phrase_recheck = false;
                    let candidates = self.index_candidates(entry, &idx, |keys| {
                        let (scored, phrase) = keys.lookup_fts(&fts_q)?;
                        needs_phrase_recheck |= phrase;
                        Ok(scored.into_iter().map(|(pk, _)| pk).collect())
                    })?;
                    let check_all = has_extra_conjuncts || needs_phrase_recheck;
                    return self.fetch_candidates(entry, &bound, snap, check_all, candidates);
                }
            }
        }

        // 4. PK-Range-Pushed MVCC Leaf Scan with late materialization for simple i64 filter predicates!
        let pk_range = where_expr.and_then(|w| try_extract_pk_range(w, entry, alias, params));
        let (pk_start, pk_end, pk_exact) = match pk_range {
            Some((s, e, exact)) => (s, e, exact),
            None => (None, None, false),
        };
        if let (Some(s), Some(e)) = (pk_start, pk_end) {
            if s >= e {
                return Ok(Vec::new());
            }
        }
        let bound_filter = if pk_exact {
            None
        } else {
            match where_expr {
                Some(w) => Some(bind_expr(w, layout, params)?),
                None => None,
            }
        };

        let vis = self.txn_mgr.visibility_guard();
        let schema = &entry.schema;
        let mut out = Vec::new();
        let mut fallback_keys: Vec<Vec<u8>> = Vec::new();

        // Fast-path detector for `col_i64 > const` / `col_i64 = const` directly on zero-copy RowView!
        let fast_i64_pred = bound_filter.as_ref().and_then(|bf| match bf {
            BoundExpr::Binary { left, op, right } => match (left.as_ref(), right.as_ref()) {
                (BoundExpr::Column(c), BoundExpr::Literal(Value::Int64(v)))
                    if schema.columns[*c].data_type == DataType::Int64
                        && matches!(
                            op,
                            BinaryOp::Eq
                                | BinaryOp::Ne
                                | BinaryOp::Lt
                                | BinaryOp::Le
                                | BinaryOp::Gt
                                | BinaryOp::Ge
                        ) =>
                {
                    Some((*c, *op, *v))
                }
                _ => None,
            },
            _ => None,
        });

        let mut cancel_tick = 0u32;
        let mut canceled = false;
        let mut failed = None;
        entry.tree.scan_range(
            pk_start.as_ref().map(|k| k.as_slice()),
            pk_end.as_ref().map(|k| k.as_slice()),
            |k, bytes| {
            cancel_tick = cancel_tick.wrapping_add(1);
            if (cancel_tick & 1023) == 0 && dovetail_common::check_query_canceled().is_err() {
                canceled = true;
                return false;
            }
            if let Ok(view) = RowView::new(bytes, schema) {
                if vis.is_visible(view.xmin(), view.xmax(), snap) {
                    if let Some((col, op, rhs)) = fast_i64_pred {
                        let pass = match view.get_i64(col) {
                            Some(lhs) => match op {
                                BinaryOp::Eq => lhs == rhs,
                                BinaryOp::Ne => lhs != rhs,
                                BinaryOp::Lt => lhs < rhs,
                                BinaryOp::Le => lhs <= rhs,
                                BinaryOp::Gt => lhs > rhs,
                                BinaryOp::Ge => lhs >= rhs,
                                _ => false,
                            },
                            None => false,
                        };
                        if !pass {
                            return true;
                        }
                        out.push(view.decode_all());
                    } else {
                        let row = view.decode_all();
                        if let Some(ref bf) = bound_filter {
                            match eval_bound(bf, &row, &self.json_dict) {
                                Ok(v) if is_truthy(&v) => out.push(row),
                                Ok(_) => {}
                                Err(e) => {
                                    failed = Some(e);
                                    return false;
                                }
                            }
                        } else {
                            out.push(row);
                        }
                    }
                } else if vis.may_have_older_version(view.xmin(), snap) {
                    fallback_keys.push(k.to_vec());
                }
            }
            true
        })?;
        drop(vis);
        if let Some(e) = failed {
            return Err(e);
        }
        if canceled {
            return Err(DovetailError::QueryCanceled);
        }

        for k in fallback_keys {
            if let Some(old_bytes) =
                self.find_older_version(&entry, &k, snap)?
            {
                if let Ok(view) = RowView::new(&old_bytes, schema) {
                    let row = view.decode_all();
                    if let Some(ref bf) = bound_filter {
                        if is_truthy(&eval_bound(bf, &row, &self.json_dict)?) {
                            out.push(row);
                        }
                    } else {
                        out.push(row);
                    }
                }
            }
        }
        Ok(out)
    }

    fn exec_hash_aggregate(
        &self,
        sel: &SelectStmt,
        layout: &RowLayout,
        rows: &[Vec<Value>],
        params: &[Value],
    ) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        if let Some(ref sets) = sel.grouping_sets {
            let mut out_cols = Vec::new();
            for item in &sel.projection {
                if let SelectItem::Expr { expr, alias } = item {
                    out_cols.push(alias.clone().unwrap_or_else(|| expr_default_name(expr)));
                }
            }
            let mut combined_rows = Vec::new();
            for active_set in sets {
                let nulled_exprs: Vec<Expr> = sel
                    .group_by
                    .iter()
                    .filter(|e| !active_set.contains(e))
                    .cloned()
                    .collect();
                let (_, set_rows) = self.exec_single_grouping_set(
                    sel,
                    active_set,
                    &nulled_exprs,
                    layout,
                    rows,
                    params,
                )?;
                combined_rows.extend(set_rows);
            }
            return Ok((out_cols, combined_rows));
        }

        self.exec_single_grouping_set(sel, &sel.group_by, &[], layout, rows, params)
    }

    fn exec_streaming_cross_join_aggregate(
        &self,
        sel: &SelectStmt,
        layout: &RowLayout,
        left_rows: &[Vec<Value>],
        right_rows: &[Vec<Value>],
        params: &[Value],
    ) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        let mut bound_groups = Vec::with_capacity(sel.group_by.len());
        for g in &sel.group_by {
            bound_groups.push(bind_expr(g, layout, params)?);
        }
        let mut agg_specs: Vec<AggSpec> = Vec::new();
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                collect_agg_specs(expr, layout, params, &mut agg_specs)?;
            }
        }
        if let Some(h) = &sel.having {
            collect_agg_specs(h, layout, params, &mut agg_specs)?;
        }

        struct GroupBucket {
            sample_row: Vec<Value>,
            accs: Vec<AggAcc>,
        }

        let mut buckets: FxHashMap<HashKey, usize> =
            FxHashMap::with_capacity_and_hasher(64, Default::default());
        let mut group_list: Vec<GroupBucket> = Vec::new();
        let left_width = left_rows.first().map(|r| r.len()).unwrap_or(0);
        let right_width = right_rows.first().map(|r| r.len()).unwrap_or(0);
        let mut scratch: Vec<Value> = Vec::with_capacity(left_width + right_width);

        for lrow in left_rows {
            dovetail_common::check_query_canceled()?;
            for (ri, rrow) in right_rows.iter().enumerate() {
                if (ri & 1023) == 0 {
                    dovetail_common::check_query_canceled()?;
                }
                scratch.clear();
                scratch.extend(lrow.iter().cloned());
                scratch.extend(rrow.iter().cloned());

                let gkey = if bound_groups.is_empty() {
                    HashKey::Int(0)
                } else if bound_groups.len() == 1 {
                    HashKey::from_value(&eval_bound(&bound_groups[0], &scratch, &self.json_dict)?)
                } else {
                    let mut parts = Vec::with_capacity(bound_groups.len());
                    for bg in &bound_groups {
                        parts.push(HashKey::from_value(&eval_bound(bg, &scratch, &self.json_dict)?));
                    }
                    HashKey::Tuple(parts)
                };

                let b_idx = if let Some(&idx) = buckets.get(&gkey) {
                    idx
                } else {
                    let idx = group_list.len();
                    let accs = agg_specs
                        .iter()
                        .map(|s| AggAcc::new(s.kind, s.distinct))
                        .collect();
                    group_list.push(GroupBucket {
                        sample_row: scratch.clone(),
                        accs,
                    });
                    buckets.insert(gkey, idx);
                    idx
                };

                let bucket = &mut group_list[b_idx];
                for (spec, acc) in agg_specs.iter().zip(&mut bucket.accs) {
                    if let Some(ref f_bound) = spec.filter {
                        if !is_truthy(&eval_bound(f_bound, &scratch, &self.json_dict)?) {
                            continue;
                        }
                    }
                    let val = match &spec.arg {
                        Some(b_arg) => eval_bound(b_arg, &scratch, &self.json_dict)?,
                        None => Value::Int64(1),
                    };
                    if let Some(ref sep_bound) = spec.sep_arg {
                        if let Value::Text(sep) = eval_bound(sep_bound, &scratch, &self.json_dict)? {
                            acc.set_separator(sep);
                        }
                    }
                    acc.update(&val);
                }
            }
        }

        if group_list.is_empty() && bound_groups.is_empty() {
            let accs = agg_specs
                .iter()
                .map(|s| AggAcc::new(s.kind, s.distinct))
                .collect();
            group_list.push(GroupBucket {
                sample_row: vec![Value::Null; layout.columns.len()],
                accs,
            });
        }

        let mut out_cols = Vec::new();
        for item in &sel.projection {
            if let SelectItem::Expr { expr, alias } = item {
                out_cols.push(alias.clone().unwrap_or_else(|| expr_default_name(expr)));
            }
        }
        let mut out_rows = Vec::with_capacity(group_list.len());
        for bucket in &group_list {
            let agg_vals: Vec<Value> = bucket
                .accs
                .iter()
                .map(|a| a.finalize_with_dict(&self.json_dict))
                .collect();
            if let Some(having) = &sel.having {
                let hv = eval_agg_expr(
                    having,
                    layout,
                    &bucket.sample_row,
                    &agg_specs,
                    &agg_vals,
                    &[],
                    params,
                    &self.json_dict,
                )?;
                if !is_truthy(&hv) {
                    continue;
                }
            }
            let mut row_out = Vec::with_capacity(sel.projection.len());
            for item in &sel.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    row_out.push(eval_agg_expr(
                        expr,
                        layout,
                        &bucket.sample_row,
                        &agg_specs,
                        &agg_vals,
                        &[],
                        params,
                        &self.json_dict,
                    )?);
                }
            }
            out_rows.push(row_out);
        }
        Ok((out_cols, out_rows))
    }

    fn exec_single_grouping_set(
        &self,
        sel: &SelectStmt,
        active_groups: &[Expr],
        nulled_exprs: &[Expr],
        layout: &RowLayout,
        rows: &[Vec<Value>],
        params: &[Value],
    ) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        let mut bound_groups = Vec::with_capacity(active_groups.len());
        for g in active_groups {
            bound_groups.push(bind_expr(g, layout, params)?);
        }

        // Collect all aggregate calls referenced in projection and HAVING
        let mut agg_specs: Vec<AggSpec> = Vec::new();
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                collect_agg_specs(expr, layout, params, &mut agg_specs)?;
            }
        }
        if let Some(h) = &sel.having {
            collect_agg_specs(h, layout, params, &mut agg_specs)?;
        }

        // Group rows using fast FxHashMap!
        struct GroupBucket {
            sample_row: Vec<Value>,
            accs: Vec<AggAcc>,
        }

        let mut buckets: FxHashMap<HashKey, usize> =
            FxHashMap::with_capacity_and_hasher(64, Default::default());
        let mut group_list: Vec<GroupBucket> = Vec::new();

        for (row_idx, row) in rows.iter().enumerate() {
            if (row_idx & 1023) == 0 {
                dovetail_common::check_query_canceled()?;
            }
            let gkey = if bound_groups.is_empty() {
                HashKey::Int(0)
            } else if bound_groups.len() == 1 {
                HashKey::from_value(&eval_bound(&bound_groups[0], row, &self.json_dict)?)
            } else {
                let mut parts = Vec::with_capacity(bound_groups.len());
                for bg in &bound_groups {
                    parts.push(HashKey::from_value(&eval_bound(bg, row, &self.json_dict)?));
                }
                HashKey::Tuple(parts)
            };

            let b_idx = if let Some(&idx) = buckets.get(&gkey) {
                idx
            } else {
                let idx = group_list.len();
                let accs = agg_specs
                    .iter()
                    .map(|s| AggAcc::new(s.kind, s.distinct))
                    .collect();
                group_list.push(GroupBucket {
                    sample_row: row.clone(),
                    accs,
                });
                buckets.insert(gkey, idx);
                idx
            };

            let bucket = &mut group_list[b_idx];
            for (spec, acc) in agg_specs.iter().zip(&mut bucket.accs) {
                if let Some(ref f_bound) = spec.filter {
                    if !is_truthy(&eval_bound(f_bound, row, &self.json_dict)?) {
                        continue;
                    }
                }
                let val = match &spec.arg {
                    Some(b_arg) => eval_bound(b_arg, row, &self.json_dict)?,
                    None => Value::Int64(1), // COUNT(*)
                };
                if let Some(ref sep_bound) = spec.sep_arg {
                    if let Value::Text(sep) = eval_bound(sep_bound, row, &self.json_dict)? {
                        acc.set_separator(sep);
                    }
                }
                acc.update(&val);
            }
        }

        // SQL standard: `SELECT COUNT(*) FROM empty_table` without GROUP BY still returns 1 row!
        if group_list.is_empty() && bound_groups.is_empty() {
            let accs = agg_specs
                .iter()
                .map(|s| AggAcc::new(s.kind, s.distinct))
                .collect();
            group_list.push(GroupBucket {
                sample_row: vec![Value::Null; layout.columns.len()],
                accs,
            });
        }

        let mut out_cols = Vec::new();
        for item in &sel.projection {
            if let SelectItem::Expr { expr, alias } = item {
                out_cols.push(alias.clone().unwrap_or_else(|| expr_default_name(expr)));
            }
        }

        let mut out_rows = Vec::with_capacity(group_list.len());
        for bucket in &group_list {
            let agg_vals: Vec<Value> = bucket
                .accs
                .iter()
                .map(|a| a.finalize_with_dict(&self.json_dict))
                .collect();
            if let Some(having) = &sel.having {
                let hv = eval_agg_expr(
                    having,
                    layout,
                    &bucket.sample_row,
                    &agg_specs,
                    &agg_vals,
                    nulled_exprs,
                    params,
                    &self.json_dict,
                )?;
                if !is_truthy(&hv) {
                    continue;
                }
            }
            let mut row_out = Vec::with_capacity(sel.projection.len());
            for item in &sel.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    row_out.push(eval_agg_expr(
                        expr,
                        layout,
                        &bucket.sample_row,
                        &agg_specs,
                        &agg_vals,
                        nulled_exprs,
                        params,
                        &self.json_dict,
                    )?);
                }
            }
            out_rows.push(row_out);
        }

        Ok((out_cols, out_rows))
    }
}

// ============================================================================
// Planner Pushdown, Index Matching & Aggregate Helpers
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AggKind {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    StringAgg,
    JsonbAgg,
}

struct AggSpec {
    ast_key: Expr,
    kind: AggKind,
    distinct: bool,
    arg: Option<BoundExpr>,
    sep_arg: Option<BoundExpr>,
    filter: Option<BoundExpr>,
}

pub(crate) struct AggAcc {
    inner: AggAccInner,
    seen: Option<HashSet<HashKey>>,
}

enum AggAccInner {
    Count(i64),
    Sum {
        int_sum: i64,
        float_sum: f64,
        dec_sum: dovetail_common::Decimal,
        is_float: bool,
        is_dec: bool,
        has_val: bool,
    },
    Avg { sum: f64, count: u64 },
    Min(Option<Value>),
    Max(Option<Value>),
    StringAgg { parts: Vec<String>, sep: String },
    JsonbAgg(Vec<Value>),
}

impl AggAcc {
    pub(crate) fn new(kind: AggKind, distinct: bool) -> Self {
        let inner = match kind {
            AggKind::Count => AggAccInner::Count(0),
            AggKind::Sum => AggAccInner::Sum {
                int_sum: 0,
                float_sum: 0.0,
                dec_sum: dovetail_common::Decimal::from_i64(0),
                is_float: false,
                is_dec: false,
                has_val: false,
            },
            AggKind::Avg => AggAccInner::Avg { sum: 0.0, count: 0 },
            AggKind::Min => AggAccInner::Min(None),
            AggKind::Max => AggAccInner::Max(None),
            AggKind::StringAgg => AggAccInner::StringAgg {
                parts: Vec::new(),
                sep: ",".to_string(),
            },
            AggKind::JsonbAgg => AggAccInner::JsonbAgg(Vec::new()),
        };
        Self {
            inner,
            seen: if distinct { Some(HashSet::new()) } else { None },
        }
    }

    pub(crate) fn set_separator(&mut self, sep: String) {
        if let AggAccInner::StringAgg { sep: s, .. } = &mut self.inner {
            *s = sep;
        }
    }

    #[inline]
    pub(crate) fn update(&mut self, v: &Value) {
        if matches!(v, Value::Null) && !matches!(self.inner, AggAccInner::JsonbAgg(_)) {
            return;
        }
        if let Some(ref mut seen) = self.seen {
            if !seen.insert(HashKey::from_value(v)) {
                return;
            }
        }
        match &mut self.inner {
            AggAccInner::Count(c) => *c += 1,
            AggAccInner::Sum {
                int_sum,
                float_sum,
                dec_sum,
                is_float,
                is_dec,
                has_val,
            } => {
                *has_val = true;
                match v {
                    Value::Int64(n) => {
                        if *is_dec {
                            if let Ok(s) = dec_sum.checked_add(dovetail_common::Decimal::from_i64(*n)) {
                                *dec_sum = s;
                            }
                        } else if *is_float {
                            *float_sum += *n as f64;
                        } else {
                            *int_sum += *n;
                        }
                    }
                    Value::Float64(f) => {
                        if !*is_float {
                            *float_sum = if *is_dec { dec_sum.to_f64() } else { *int_sum as f64 };
                            *is_float = true;
                            *is_dec = false;
                        }
                        *float_sum += *f;
                    }
                    Value::Decimal(d) => {
                        if !*is_dec && !*is_float {
                            *dec_sum = dovetail_common::Decimal::from_i64(*int_sum);
                            *is_dec = true;
                        }
                        if *is_dec {
                            if let Ok(s) = dec_sum.checked_add(*d) {
                                *dec_sum = s;
                            }
                        } else {
                            *float_sum += d.to_f64();
                        }
                    }
                    _ => {}
                }
            }
            AggAccInner::Avg { sum, count } => match v {
                Value::Int64(n) => {
                    *sum += *n as f64;
                    *count += 1;
                }
                Value::Float64(f) => {
                    *sum += *f;
                    *count += 1;
                }
                Value::Decimal(d) => {
                    *sum += d.to_f64();
                    *count += 1;
                }
                _ => {}
            },
            AggAccInner::Min(cur) => match cur {
                None => *cur = Some(v.clone()),
                Some(existing) => {
                    if compare_values(v, existing) == Some(Ordering::Less) {
                        *cur = Some(v.clone());
                    }
                }
            },
            AggAccInner::Max(cur) => match cur {
                None => *cur = Some(v.clone()),
                Some(existing) => {
                    if compare_values(v, existing) == Some(Ordering::Greater) {
                        *cur = Some(v.clone());
                    }
                }
            },
            AggAccInner::StringAgg { parts, .. } => {
                parts.push(match v {
                    Value::Text(s) => s.clone(),
                    Value::Int64(n) => n.to_string(),
                    Value::Float64(f) => f.to_string(),
                    Value::Bool(b) => b.to_string(),
                    Value::Timestamp(t) | Value::TimestampTz(t) => t.to_string(),
                    Value::Decimal(d) => d.to_string(),
                    Value::Date(d) => dovetail_common::format_date_days(*d),
                    Value::Time(t) => dovetail_common::format_time_micros(*t),
                    Value::Uuid(u) => dovetail_common::format_uuid(u),
                    _ => format!("{:?}", v),
                });
            }
            AggAccInner::JsonbAgg(items) => {
                items.push(v.clone());
            }
        }
    }

    pub(crate) fn finalize(&self) -> Value {
        self.finalize_with_dict(&dovetail_json::JsonKeyDict::new())
    }

    pub(crate) fn finalize_with_dict(&self, dict: &dovetail_json::JsonKeyDict) -> Value {
        match &self.inner {
            AggAccInner::Count(c) => Value::Int64(*c),
            AggAccInner::Sum {
                int_sum,
                float_sum,
                dec_sum,
                is_float,
                is_dec,
                has_val,
            } => {
                if !*has_val {
                    Value::Null
                } else if *is_dec {
                    Value::Decimal(*dec_sum)
                } else if *is_float {
                    Value::Float64(*float_sum)
                } else {
                    Value::Int64(*int_sum)
                }
            }
            AggAccInner::Avg { sum, count } => {
                if *count == 0 {
                    Value::Null
                } else {
                    Value::Float64(*sum / (*count as f64))
                }
            }
            AggAccInner::Min(v) | AggAccInner::Max(v) => v.clone().unwrap_or(Value::Null),
            AggAccInner::StringAgg { parts, sep } => {
                if parts.is_empty() {
                    Value::Null
                } else {
                    Value::Text(parts.join(sep))
                }
            }
            AggAccInner::JsonbAgg(items) => {
                if items.is_empty() {
                    return Value::Null;
                }
                match crate::exec::expr::sql_values_to_djb_array(items, dict) {
                    Ok(bytes) => Value::Jsonb(bytes),
                    Err(_) => Value::Null,
                }
            }
        }
    }
}

pub(crate) fn agg_kind_of(name: &str) -> Option<AggKind> {
    match name {
        "count" => Some(AggKind::Count),
        "sum" => Some(AggKind::Sum),
        "avg" => Some(AggKind::Avg),
        "min" => Some(AggKind::Min),
        "max" => Some(AggKind::Max),
        "string_agg" | "group_concat" => Some(AggKind::StringAgg),
        "jsonb_agg" | "json_agg" | "array_agg" => Some(AggKind::JsonbAgg),
        _ => None,
    }
}

pub(crate) fn has_aggregates(items: &[SelectItem]) -> bool {
    items.iter().any(|it| match it {
        SelectItem::Expr { expr, .. } => expr_contains_agg(expr),
        _ => false,
    })
}

fn expr_contains_agg(e: &Expr) -> bool {
    match e {
        Expr::Function {
            name, args, over, ..
        } => {
            if over.is_some() {
                return false; // Window functions (`SUM(...) OVER (...)`) are NOT GROUP BY aggregates!
            }
            agg_kind_of(name).is_some() || args.iter().any(expr_contains_agg)
        }
        Expr::BinaryOp { left, right, .. } => expr_contains_agg(left) || expr_contains_agg(right),
        Expr::UnaryOp { expr, .. } | Expr::Cast { expr, .. } | Expr::IsNull { expr, .. } => {
            expr_contains_agg(expr)
        }
        _ => false,
    }
}

fn collect_agg_specs(
    e: &Expr,
    layout: &RowLayout,
    params: &[Value],
    out: &mut Vec<AggSpec>,
) -> Result<()> {
    match e {
        Expr::Function {
            name,
            args,
            distinct,
            filter,
            over,
        } => {
            if over.is_none() {
                if let Some(kind) = agg_kind_of(name) {
                    if !out.iter().any(|s| s.ast_key == *e) {
                        let arg = if !args.is_empty()
                            && !matches!(&args[0], Expr::Column { table: None, name } if name == "*")
                        {
                            Some(bind_expr(&args[0], layout, params)?)
                        } else {
                            None
                        };
                        let sep_arg = if kind == AggKind::StringAgg && args.len() >= 2 {
                            Some(bind_expr(&args[1], layout, params)?)
                        } else {
                            None
                        };
                        let bound_filter = match filter {
                            Some(fe) => Some(bind_expr(fe, layout, params)?),
                            None => None,
                        };
                        out.push(AggSpec {
                            ast_key: e.clone(),
                            kind,
                            distinct: *distinct,
                            arg,
                            sep_arg,
                            filter: bound_filter,
                        });
                    }
                    return Ok(());
                }
            }
            for a in args {
                collect_agg_specs(a, layout, params, out)?;
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            collect_agg_specs(left, layout, params, out)?;
            collect_agg_specs(right, layout, params, out)?;
        }
        Expr::UnaryOp { expr, .. } | Expr::Cast { expr, .. } | Expr::IsNull { expr, .. } => {
            collect_agg_specs(expr, layout, params, out)?;
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn eval_agg_expr(
    e: &Expr,
    layout: &RowLayout,
    sample_row: &[Value],
    specs: &[AggSpec],
    agg_vals: &[Value],
    nulled_exprs: &[Expr],
    params: &[Value],
    dict: &dovetail_json::JsonKeyDict,
) -> Result<Value> {
    if let Some(pos) = specs.iter().position(|s| s.ast_key == *e) {
        return Ok(agg_vals[pos].clone());
    }
    if nulled_exprs.iter().any(|ne| ne == e) {
        return Ok(Value::Null);
    }
    match e {
        Expr::BinaryOp { left, op, right } => {
            let lv = eval_agg_expr(
                left,
                layout,
                sample_row,
                specs,
                agg_vals,
                nulled_exprs,
                params,
                dict,
            )?;
            let rv = eval_agg_expr(
                right,
                layout,
                sample_row,
                specs,
                agg_vals,
                nulled_exprs,
                params,
                dict,
            )?;
            let b = BoundExpr::Binary {
                left: Box::new(BoundExpr::Literal(lv)),
                op: *op,
                right: Box::new(BoundExpr::Literal(rv)),
            };
            eval_bound(&b, &[], dict)
        }
        Expr::Cast { expr, data_type } => {
            let v = eval_agg_expr(
                expr,
                layout,
                sample_row,
                specs,
                agg_vals,
                nulled_exprs,
                params,
                dict,
            )?;
            cast_value(v, *data_type, dict)
        }
        _ => {
            let b = bind_expr(e, layout, params)?;
            eval_bound(&b, sample_row, dict)
        }
    }
}

fn literal_to_value(lit: &Literal) -> Value {
    match lit {
        Literal::Null => Value::Null,
        Literal::Bool(b) => Value::Bool(*b),
        Literal::Int(n) => Value::Int64(*n),
        Literal::Float(f) => Value::Float64(*f),
        Literal::String(s) => Value::Text(s.clone()),
    }
}

pub(crate) fn expr_default_name(e: &Expr) -> String {
    match e {
        Expr::Column { name, .. } => name.clone(),
        Expr::Function { name, .. } => name.clone(),
        _ => "expr".into(),
    }
}

pub(crate) fn combine_and(mut exprs: Vec<Expr>) -> Option<Expr> {
    if exprs.is_empty() {
        return None;
    }
    let mut acc = exprs.remove(0);
    for e in exprs {
        acc = Expr::BinaryOp {
            left: Box::new(acc),
            op: BinaryOp::And,
            right: Box::new(e),
        };
    }
    Some(acc)
}

pub(crate) fn partition_pushdown_predicates(
    conjuncts: Vec<Expr>,
    table_layout: &RowLayout,
    params: &[Value],
) -> (Option<Expr>, Vec<Expr>) {
    let mut pushed = Vec::new();
    let mut rest = Vec::new();
    for c in conjuncts {
        if bind_expr(&c, table_layout, params).is_ok() {
            pushed.push(c);
        } else {
            rest.push(c);
        }
    }
    (combine_and(pushed), rest)
}

fn eval_const_i64(e: &Expr, params: &[Value]) -> Option<i64> {
    match e {
        Expr::Literal(Literal::Int(n)) => Some(*n),
        Expr::Param(idx) if *idx >= 1 && *idx <= params.len() => match params[*idx - 1] {
            Value::Int64(n) => Some(n),
            _ => None,
        },
        _ => None,
    }
}

fn eval_const_str(e: &Expr, params: &[Value]) -> Option<String> {
    match e {
        Expr::Literal(Literal::String(s)) => Some(s.clone()),
        Expr::Param(idx) if *idx >= 1 && *idx <= params.len() => match &params[*idx - 1] {
            Value::Text(s) => Some(s.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn matches_col(e: &Expr, alias: &str, col_name: &str) -> bool {
    match e {
        Expr::Column { table: None, name } => name.eq_ignore_ascii_case(col_name),
        Expr::Column {
            table: Some(t),
            name,
        } => t.eq_ignore_ascii_case(alias) && name.eq_ignore_ascii_case(col_name),
        _ => false,
    }
}

/// Extracts B+Tree key bounds `(start_inclusive, end_exclusive, exact_predicate)` for simple
/// PK range predicates (`pk <= N`, `pk < N`, `pk >= N`, `pk > N`, `pk BETWEEN A AND B`).
pub(crate) fn try_extract_pk_range(
    expr: &Expr,
    entry: &TableEntry,
    alias: &str,
    params: &[Value],
) -> Option<(Option<[u8; 8]>, Option<[u8; 8]>, bool)> {
    if entry.constraints.synthetic_pk {
        return None;
    }
    let pk_col = &entry.schema.columns[entry.schema.primary_key_col];
    if pk_col.data_type != DataType::Int64 {
        return None;
    }
    let pk_name = &pk_col.name;
    let is_pk = |e: &Expr| match e {
        Expr::Column { table: None, name } => name.eq_ignore_ascii_case(pk_name),
        Expr::Column {
            table: Some(t),
            name,
        } => {
            (t.eq_ignore_ascii_case(alias) || t.eq_ignore_ascii_case(&entry.schema.name))
                && name.eq_ignore_ascii_case(pk_name)
        }
        _ => false,
    };
    let const_i64 = |e: &Expr| -> Option<i64> {
        match e {
            Expr::Literal(Literal::Int(v)) => Some(*v),
            Expr::Param(p) if *p >= 1 => match params.get(*p - 1) {
                Some(Value::Int64(v)) => Some(*v),
                _ => None,
            },
            _ => None,
        }
    };
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOp::And,
            right,
        } => {
            let l = try_extract_pk_range(left, entry, alias, params);
            let r = try_extract_pk_range(right, entry, alias, params);
            match (l, r) {
                (Some((ls, le, l_exact)), Some((rs, re, r_exact))) => {
                    let start = match (ls, rs) {
                        (Some(a), Some(b)) => Some(if a >= b { a } else { b }),
                        (a, b) => a.or(b),
                    };
                    let end = match (le, re) {
                        (Some(a), Some(b)) => Some(if a <= b { a } else { b }),
                        (a, b) => a.or(b),
                    };
                    Some((start, end, l_exact && r_exact))
                }
                (Some((s, e, _)), None) | (None, Some((s, e, _))) => Some((s, e, false)),
                (None, None) => None,
            }
        }
        Expr::BinaryOp { left, op, right } => {
            let (cmp_op, bound) = if is_pk(left) {
                (*op, const_i64(right)?)
            } else if is_pk(right) {
                let flipped = match op {
                    BinaryOp::Lt => BinaryOp::Gt,
                    BinaryOp::Le => BinaryOp::Ge,
                    BinaryOp::Gt => BinaryOp::Lt,
                    BinaryOp::Ge => BinaryOp::Le,
                    _ => return None,
                };
                (flipped, const_i64(left)?)
            } else {
                return None;
            };
            match cmp_op {
                BinaryOp::Ge => Some((Some(dovetail_storage::encode_i64_key(bound)), None, true)),
                BinaryOp::Gt => {
                    let next = bound.checked_add(1)?;
                    Some((Some(dovetail_storage::encode_i64_key(next)), None, true))
                }
                BinaryOp::Lt => Some((None, Some(dovetail_storage::encode_i64_key(bound)), true)),
                BinaryOp::Le => {
                    let next = bound.checked_add(1)?;
                    Some((None, Some(dovetail_storage::encode_i64_key(next)), true))
                }
                _ => None,
            }
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            negated: false,
        } if is_pk(inner) => {
            let lo = const_i64(low)?;
            let hi = const_i64(high)?;
            let hi_next = hi.checked_add(1)?;
            Some((
                Some(dovetail_storage::encode_i64_key(lo)),
                Some(dovetail_storage::encode_i64_key(hi_next)),
                true,
            ))
        }
        Expr::InList { .. } | Expr::Function { .. } => {
            let pks = pk_in_list(expr, entry, alias, params)?;
            Some((
                Some(dovetail_storage::encode_i64_key(*pks.first()?)),
                Some(dovetail_storage::encode_i64_key(pks.last()?.checked_add(1)?)),
                false,
            ))
        }
        _ => None,
    }
}

/// The sorted keys of `pk IN (1, 2, 3)` or `pk = ANY($1)`.
fn pk_in_list(e: &Expr, entry: &TableEntry, alias: &str, params: &[Value]) -> Option<Vec<i64>> {
    let expr = match e {
        Expr::InList { expr, negated: false, .. } => expr.as_ref(),
        Expr::Function { name, args, .. } if name == "__quantified" => match args.as_slice() {
            [expr, _, Expr::Literal(Literal::String(op)), Expr::Literal(Literal::Bool(false))]
                if op == "=" => expr,
            _ => return None,
        },
        _ => return None,
    };
    let pk_col = &entry.schema.columns[entry.schema.primary_key_col];
    if entry.constraints.synthetic_pk
        || pk_col.data_type != DataType::Int64
        || !matches_col(expr, alias, &pk_col.name)
    {
        return None;
    }
    let mut pks = match e {
        Expr::InList { list, .. } => {
            list.iter().map(|v| eval_const_i64(v, params)).collect::<Option<Vec<i64>>>()?
        }
        Expr::Function { args, .. } => crate::exec::expr::const_array_elements(&args[1], params)?
            .into_iter()
            .filter(|v| !matches!(v, Value::Null))
            .map(|v| match v {
                Value::Int64(n) => Some(n),
                Value::Text(s) => s.trim().parse().ok(),
                _ => None,
            })
            .collect::<Option<Vec<i64>>>()?,
        _ => return None,
    };
    pks.sort_unstable();
    pks.dedup();
    Some(pks)
}

/// The sorted keys to look up if a condition of `w` is `pk IN (1, 2, 3)`.
pub(crate) fn try_extract_pk_in(
    w: &Expr,
    entry: &TableEntry,
    alias: &str,
    params: &[Value],
) -> Option<Vec<i64>> {
    let mut conjuncts = Vec::new();
    flatten_and(w, &mut conjuncts);
    conjuncts.into_iter().find_map(|c| pk_in_list(c, entry, alias, params))
}

pub(crate) fn try_extract_pk_eq(
    w: &Expr,
    entry: &TableEntry,
    alias: &str,
    params: &[Value],
) -> Option<i64> {
    if entry.constraints.synthetic_pk {
        return None;
    }
    let pk_name = &entry.schema.columns[entry.schema.primary_key_col].name;
    let mut conjuncts = Vec::new();
    flatten_and(w, &mut conjuncts);
    for &c in &conjuncts {
        if let Expr::BinaryOp {
            left,
            op: BinaryOp::Eq,
            right,
        } = c
        {
            if matches_col(left, alias, pk_name) {
                if let Some(v) = eval_const_i64(right, params) {
                    return Some(v);
                }
            }
            if matches_col(right, alias, pk_name) {
                if let Some(v) = eval_const_i64(left, params) {
                    return Some(v);
                }
            }
        }
    }
    None
}

#[derive(Debug)]
pub(crate) enum ScalarIndexQuery {
    EqStr(String),
    EqI64(i64),
    EqBool(bool),
    RangeI64(Option<i64>, Option<i64>),
}

fn eval_const_bool(e: &Expr, params: &[Value]) -> Option<bool> {
    match e {
        Expr::Literal(Literal::Bool(b)) => Some(*b),
        Expr::Param(idx) if *idx >= 1 && *idx <= params.len() => match params[*idx - 1] {
            Value::Bool(b) => Some(b),
            _ => None,
        },
        _ => None,
    }
}

/// Returns true if a partial index's `WHERE` predicate is implied by the query's `WHERE` conjuncts.
fn partial_index_matches_query(
    idx: &crate::JsonIndex,
    query_conjuncts: &[&Expr],
    alias: &str,
) -> bool {
    let Some((_, ref pred_ast, _)) = idx.predicate else {
        return true;
    };
    let mut pred_conjuncts = Vec::new();
    flatten_and(pred_ast, &mut pred_conjuncts);
    pred_conjuncts.iter().all(|pc| {
        query_conjuncts
            .iter()
            .any(|qc| expr_equiv_ignore_alias(pc, qc, alias))
    })
}

fn expr_equiv_ignore_alias(a: &Expr, b: &Expr, alias: &str) -> bool {
    match (a, b) {
        (
            Expr::Column { table: ta, name: na },
            Expr::Column { table: tb, name: nb },
        ) => {
            if !na.eq_ignore_ascii_case(nb) {
                return false;
            }
            match (ta, tb) {
                (None, None) => true,
                (Some(t), None) | (None, Some(t)) => t.eq_ignore_ascii_case(alias),
                (Some(t1), Some(t2)) => t1.eq_ignore_ascii_case(t2),
            }
        }
        (
            Expr::BinaryOp {
                left: la,
                op: oa,
                right: ra,
            },
            Expr::BinaryOp {
                left: lb,
                op: ob,
                right: rb,
            },
        ) => {
            oa == ob
                && expr_equiv_ignore_alias(la, lb, alias)
                && expr_equiv_ignore_alias(ra, rb, alias)
        }
        (
            Expr::UnaryOp { op: oa, expr: ea },
            Expr::UnaryOp { op: ob, expr: eb },
        ) => oa == ob && expr_equiv_ignore_alias(ea, eb, alias),
        (
            Expr::IsNull {
                expr: ea,
                negated: na,
            },
            Expr::IsNull {
                expr: eb,
                negated: nb,
            },
        ) => na == nb && expr_equiv_ignore_alias(ea, eb, alias),
        _ => a == b,
    }
}

fn eval_const_typed(e: &Expr, dt: DataType, params: &[Value]) -> Option<Value> {
    let empty_layout = RowLayout {
        columns: Vec::new(),
    };
    let bound = bind_expr(e, &empty_layout, params).ok()?;
    let empty_dict = dovetail_json::JsonKeyDict::new();
    let v = eval_bound(&bound, &[], &empty_dict).ok()?;
    if matches!(v, Value::Null) {
        return None;
    }
    if v.data_type() == Some(dt) {
        Some(v)
    } else {
        cast_value(v, dt, &empty_dict).ok()
    }
}

/// Matches a Multi-Column Composite B+Tree index using the leftmost-prefix rule:
/// picks the composite index whose leading columns have the longest contiguous `col = const` match!
pub(crate) fn try_match_composite_btree_index(
    w: &Expr,
    entry: &TableEntry,
    alias: &str,
    params: &[Value],
) -> Option<(String, Vec<Value>)> {
    let indexes = entry.json_indexes.read().unwrap();
    if indexes.is_empty() {
        return None;
    }
    let mut conjuncts = Vec::new();
    flatten_and(w, &mut conjuncts);

    let mut best: Option<(String, Vec<Value>)> = None;
    for idx in indexes.values() {
        let crate::JsonIndexKind::CompositeBTree { col_indices } = &idx.kind else {
            continue;
        };
        if !partial_index_matches_query(idx, &conjuncts, alias) {
            continue;
        }
        let mut matched_vals: Vec<Value> = Vec::new();
        for &ci in col_indices {
            let col_def = &entry.schema.columns[ci];
            let col_name = col_def.name.as_str();
            let mut found: Option<Value> = None;
            for &c in &conjuncts {
                if let Expr::BinaryOp {
                    left,
                    op: BinaryOp::Eq,
                    right,
                } = c
                {
                    let rhs_expr = if matches_col(left, alias, col_name) {
                        right.as_ref()
                    } else if matches_col(right, alias, col_name) {
                        left.as_ref()
                    } else {
                        continue;
                    };
                    found = match col_def.data_type {
                        DataType::Text => eval_const_str(rhs_expr, params).map(Value::Text),
                        DataType::Int64 | DataType::Timestamp | DataType::TimestampTz => {
                            eval_const_i64(rhs_expr, params).map(Value::Int64)
                        }
                        DataType::Bool => eval_const_bool(rhs_expr, params).map(Value::Bool),
                        DataType::Date | DataType::Time | DataType::Uuid | DataType::Decimal => {
                            eval_const_typed(rhs_expr, col_def.data_type, params)
                        }
                        _ => None,
                    };
                    if found.is_some() {
                        break;
                    }
                }
            }
            if let Some(v) = found {
                matched_vals.push(v);
            } else {
                break; // Leftmost-prefix rule stops at the first unmatched column
            }
        }
        // Only prefer Composite index when matching >= 2 prefix cols (or >= 1 if no single-col match)
        if !matched_vals.is_empty()
            && best
                .as_ref()
                .map_or(true, |(_, bv)| matched_vals.len() > bv.len())
        {
            best = Some((idx.name.clone(), matched_vals));
        }
    }
    best
}

/// Returns `Some((min_inclusive, max_inclusive))` ONLY when EVERY conjunct in `w` is an exact
/// equality or range predicate on `col_name` (Int64/Timestamp), guaranteeing a covering index-only
/// scan needs zero residual predicate checks!
pub(crate) fn where_covered_by_i64_range(
    w: &Expr,
    alias: &str,
    col_name: &str,
    params: &[Value],
) -> Option<(Option<i64>, Option<i64>)> {
    let mut conjuncts = Vec::new();
    flatten_and(w, &mut conjuncts);
    if conjuncts.is_empty() {
        return None;
    }
    let mut min_inc: Option<i64> = None;
    let mut max_inc: Option<i64> = None;
    for &c in &conjuncts {
        match c {
            Expr::Between {
                expr,
                low,
                high,
                negated: false,
            } if matches_col(expr, alias, col_name) => {
                let lo = eval_const_i64(low, params)?;
                let hi = eval_const_i64(high, params)?;
                min_inc = Some(min_inc.map_or(lo, |cur| cur.max(lo)));
                max_inc = Some(max_inc.map_or(hi, |cur| cur.min(hi)));
            }
            Expr::BinaryOp { left, op, right } => {
                let (eff_op, val) = if matches_col(left, alias, col_name) {
                    (*op, eval_const_i64(right, params)?)
                } else if matches_col(right, alias, col_name) {
                    let flipped = match op {
                        BinaryOp::Lt => BinaryOp::Gt,
                        BinaryOp::Le => BinaryOp::Ge,
                        BinaryOp::Gt => BinaryOp::Lt,
                        BinaryOp::Ge => BinaryOp::Le,
                        BinaryOp::Eq => BinaryOp::Eq,
                        _ => return None,
                    };
                    (flipped, eval_const_i64(left, params)?)
                } else {
                    return None;
                };
                match eff_op {
                    BinaryOp::Eq => {
                        min_inc = Some(min_inc.map_or(val, |cur| cur.max(val)));
                        max_inc = Some(max_inc.map_or(val, |cur| cur.min(val)));
                    }
                    BinaryOp::Ge => {
                        min_inc = Some(min_inc.map_or(val, |cur| cur.max(val)));
                    }
                    BinaryOp::Gt => {
                        if val == i64::MAX {
                            return Some((Some(1), Some(0)));
                        }
                        let lo = val + 1;
                        min_inc = Some(min_inc.map_or(lo, |cur| cur.max(lo)));
                    }
                    BinaryOp::Le => {
                        max_inc = Some(max_inc.map_or(val, |cur| cur.min(val)));
                    }
                    BinaryOp::Lt => {
                        if val == i64::MIN {
                            return Some((Some(1), Some(0)));
                        }
                        let hi = val - 1;
                        max_inc = Some(max_inc.map_or(hi, |cur| cur.min(hi)));
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    Some((min_inc, max_inc))
}

pub(crate) fn try_match_scalar_btree_index(
    w: &Expr,
    entry: &TableEntry,
    alias: &str,
    params: &[Value],
) -> Option<(String, ScalarIndexQuery)> {
    let indexes = entry.json_indexes.read().unwrap();
    if indexes.is_empty() {
        return None;
    }
    let mut conjuncts = Vec::new();
    flatten_and(w, &mut conjuncts);

    // Pass 1: exact equality match on any ScalarBTree index (highest selectivity!)
    for idx in indexes.values() {
        if !matches!(idx.kind, crate::JsonIndexKind::ScalarBTree) {
            continue;
        }
        if !partial_index_matches_query(idx, &conjuncts, alias) {
            continue;
        }
        let col_def = &entry.schema.columns[idx.json_col_idx];
        let col_name = col_def.name.as_str();
        for &c in &conjuncts {
            if let Expr::BinaryOp {
                left,
                op: BinaryOp::Eq,
                right,
            } = c
            {
                let rhs_expr = if matches_col(left, alias, col_name) {
                    right.as_ref()
                } else if matches_col(right, alias, col_name) {
                    left.as_ref()
                } else {
                    continue;
                };
                match col_def.data_type {
                    DataType::Text => {
                        if let Some(s) = eval_const_str(rhs_expr, params) {
                            return Some((idx.name.clone(), ScalarIndexQuery::EqStr(s)));
                        }
                    }
                    DataType::Int64 | DataType::Timestamp | DataType::TimestampTz => {
                        if let Some(n) = eval_const_i64(rhs_expr, params) {
                            return Some((idx.name.clone(), ScalarIndexQuery::EqI64(n)));
                        }
                    }
                    DataType::Bool => {
                        if let Some(b) = eval_const_bool(rhs_expr, params) {
                            return Some((idx.name.clone(), ScalarIndexQuery::EqBool(b)));
                        }
                    }
                    DataType::Date => {
                        if let Some(Value::Date(d)) =
                            eval_const_typed(rhs_expr, DataType::Date, params)
                        {
                            return Some((idx.name.clone(), ScalarIndexQuery::EqI64(d as i64)));
                        }
                    }
                    DataType::Time => {
                        if let Some(Value::Time(t)) =
                            eval_const_typed(rhs_expr, DataType::Time, params)
                        {
                            return Some((idx.name.clone(), ScalarIndexQuery::EqI64(t)));
                        }
                    }
                    DataType::Uuid => {
                        if let Some(Value::Uuid(u)) =
                            eval_const_typed(rhs_expr, DataType::Uuid, params)
                        {
                            return Some((
                                idx.name.clone(),
                                ScalarIndexQuery::EqStr(dovetail_common::format_uuid(&u)),
                            ));
                        }
                    }
                    DataType::Decimal => {
                        if let Some(Value::Decimal(d)) =
                            eval_const_typed(rhs_expr, DataType::Decimal, params)
                        {
                            return Some((
                                idx.name.clone(),
                                ScalarIndexQuery::EqStr(d.normalize().to_string()),
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Pass 2: range match (`BETWEEN`, `>=`, `>`, `<=`, `<`) on an Int64/Timestamp ScalarBTree index!
    for idx in indexes.values() {
        if !matches!(idx.kind, crate::JsonIndexKind::ScalarBTree) {
            continue;
        }
        if !partial_index_matches_query(idx, &conjuncts, alias) {
            continue;
        }
        let col_def = &entry.schema.columns[idx.json_col_idx];
        if !matches!(col_def.data_type, DataType::Int64 | DataType::Timestamp | DataType::TimestampTz) {
            continue;
        }
        let col_name = col_def.name.as_str();
        let mut lo: Option<i64> = None;
        let mut hi: Option<i64> = None;

        for &c in &conjuncts {
            match c {
                Expr::Between {
                    expr,
                    low,
                    high,
                    negated: false,
                } if matches_col(expr, alias, col_name) => {
                    if let (Some(l), Some(h)) =
                        (eval_const_i64(low, params), eval_const_i64(high, params))
                    {
                        lo = Some(lo.map_or(l, |cur| cur.max(l)));
                        hi = Some(hi.map_or(h, |cur| cur.min(h)));
                    }
                }
                Expr::BinaryOp { left, op, right } => {
                    let (eff_op, val_opt) = if matches_col(left, alias, col_name) {
                        (*op, eval_const_i64(right, params))
                    } else if matches_col(right, alias, col_name) {
                        let flipped = match op {
                            BinaryOp::Lt => BinaryOp::Gt,
                            BinaryOp::Le => BinaryOp::Ge,
                            BinaryOp::Gt => BinaryOp::Lt,
                            BinaryOp::Ge => BinaryOp::Le,
                            _ => continue,
                        };
                        (flipped, eval_const_i64(left, params))
                    } else {
                        continue;
                    };
                    if let Some(v) = val_opt {
                        match eff_op {
                            BinaryOp::Ge => lo = Some(lo.map_or(v, |cur| cur.max(v))),
                            BinaryOp::Gt => {
                                let v1 = v.saturating_add(1);
                                lo = Some(lo.map_or(v1, |cur| cur.max(v1)));
                            }
                            BinaryOp::Le => hi = Some(hi.map_or(v, |cur| cur.min(v))),
                            BinaryOp::Lt => {
                                let v1 = v.saturating_sub(1);
                                hi = Some(hi.map_or(v1, |cur| cur.min(v1)));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if lo.is_some() || hi.is_some() {
            return Some((idx.name.clone(), ScalarIndexQuery::RangeI64(lo, hi)));
        }
    }

    None
}

pub(crate) fn try_match_json_expr_index(
    w: &Expr,
    entry: &TableEntry,
    alias: &str,
    params: &[Value],
) -> Option<(String, String)> {
    let indexes = entry.json_indexes.read().unwrap();
    if indexes.is_empty() {
        return None;
    }
    let mut conjuncts = Vec::new();
    flatten_and(w, &mut conjuncts);
    for &c in &conjuncts {
        if let Expr::BinaryOp {
            left,
            op: BinaryOp::Eq,
            right,
        } = c
        {
            if let (
                Expr::BinaryOp {
                    left: col_expr,
                    op: BinaryOp::JsonArrowText,
                    right: path_expr,
                },
                Some(target_val),
            ) = (left.as_ref(), eval_const_str(right, params))
            {
                if crate::json_index::may_be_json_container(&target_val) {
                    continue;
                }
                if let Some(path_str) = eval_const_str(path_expr, params) {
                    for idx in indexes.values() {
                        if !partial_index_matches_query(idx, &conjuncts, alias) {
                            continue;
                        }
                        if let crate::JsonIndexKind::PathExpression { path_str: idx_p, .. } =
                            &idx.kind
                        {
                            let col_name = &entry.schema.columns[idx.json_col_idx].name;
                            if idx_p == &path_str && matches_col(col_expr, alias, col_name) {
                                return Some((idx.name.clone(), target_val));
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

pub(crate) enum GinQueryKind {
    Contains(String),
    KeyExists(String),
}

pub(crate) fn try_match_json_gin_index(
    w: &Expr,
    entry: &TableEntry,
    alias: &str,
    params: &[Value],
) -> Option<(String, GinQueryKind)> {
    let indexes = entry.json_indexes.read().unwrap();
    if indexes.is_empty() {
        return None;
    }
    let mut conjuncts = Vec::new();
    flatten_and(w, &mut conjuncts);
    for &c in &conjuncts {
        if let Expr::BinaryOp { left, op, right } = c {
            let kind = match op {
                BinaryOp::JsonContains => eval_const_str(right, params).map(GinQueryKind::Contains),
                BinaryOp::JsonKeyExists => {
                    eval_const_str(right, params).map(GinQueryKind::KeyExists)
                }
                _ => None,
            };
            if let Some(q) = kind {
                for idx in indexes.values() {
                    if !partial_index_matches_query(idx, &conjuncts, alias) {
                        continue;
                    }
                    if matches!(idx.kind, crate::JsonIndexKind::Gin) {
                        let col_name = &entry.schema.columns[idx.json_col_idx].name;
                        if matches_col(left, alias, col_name) {
                            return Some((idx.name.clone(), q));
                        }
                    }
                }
            }
        }
    }
    None
}

/// Matches `col @@ 'fts query'` or `fts_match(col, 'fts query')` against a persistent FTS index.
/// Returns `(index_name, query_string, has_other_conjuncts)`.
pub(crate) fn try_match_fts_index(
    w: &Expr,
    entry: &TableEntry,
    alias: &str,
    params: &[Value],
) -> Option<(String, String, bool)> {
    let indexes = entry.json_indexes.read().unwrap();
    if indexes.is_empty() {
        return None;
    }
    let mut conjuncts = Vec::new();
    flatten_and(w, &mut conjuncts);
    let has_extra = conjuncts.len() > 1;
    for &c in &conjuncts {
        let matched_pair: Option<(&Expr, String)> = match c {
            Expr::BinaryOp {
                left,
                op: BinaryOp::JsonPathMatch,
                right,
            } => eval_const_str(right, params).map(|q| (left.as_ref(), q)),
            Expr::Function { name, args, .. }
                if name.eq_ignore_ascii_case("fts_match") && args.len() == 2 =>
            {
                eval_const_str(&args[1], params).map(|q| (&args[0], q))
            }
            _ => None,
        };
        if let Some((col_expr, query_str)) = matched_pair {
            for idx in indexes.values() {
                if !partial_index_matches_query(idx, &conjuncts, alias) {
                    continue;
                }
                if matches!(idx.kind, crate::JsonIndexKind::Fts) {
                    let col_name = &entry.schema.columns[idx.json_col_idx].name;
                    if matches_col(col_expr, alias, col_name) {
                        return Some((idx.name.clone(), query_str, has_extra));
                    }
                }
            }
        }
    }
    None
}

/// Detects `left.fk_col = right.pk_col` (where `right.pk_col` is `right`'s primary key) for Index Nested Loop Join.
fn try_match_pk_inlj(
    on_expr: &Expr,
    left_layout: &RowLayout,
    right_layout: &RowLayout,
    right_entry: &TableEntry,
) -> Option<usize> {
    let Expr::BinaryOp {
        left,
        op: BinaryOp::Eq,
        right,
    } = on_expr
    else {
        return None;
    };
    if right_entry.constraints.synthetic_pk {
        return None;
    }
    let pk_col = right_entry.schema.primary_key_col;
    if right_entry.schema.columns[pk_col].data_type != DataType::Int64 {
        return None;
    }
    let (Expr::Column { table: lt, name: ln }, Expr::Column { table: rt, name: rn }) =
        (left.as_ref(), right.as_ref())
    else {
        return None;
    };

    if let (Ok(lc), Ok(rc)) = (
        left_layout.resolve(lt.as_deref(), ln),
        right_layout.resolve(rt.as_deref(), rn),
    ) {
        if rc == pk_col {
            return Some(lc);
        }
    }
    if let (Ok(rc), Ok(lc)) = (
        right_layout.resolve(lt.as_deref(), ln),
        left_layout.resolve(rt.as_deref(), rn),
    ) {
        if rc == pk_col {
            return Some(lc);
        }
    }
    None
}

/// Rows found by `Database::find_matching_rows`.
pub(crate) enum MatchedRows {
    Decoded(std::vec::IntoIter<(i64, Vec<Value>)>),
    Encoded(EncodedRows),
}

impl MatchedRows {
    /// The primary keys of the remaining rows.
    pub(crate) fn into_keys(self) -> Vec<[u8; 8]> {
        match self {
            MatchedRows::Decoded(rows) => rows.map(|(pk, _)| dovetail_storage::encode_i64_key(pk)).collect(),
            MatchedRows::Encoded(rows) => {
                rows.rows[rows.next..].iter().map(|&(pk, _)| dovetail_storage::encode_i64_key(pk)).collect()
            }
        }
    }
}

impl MatchedRows {
    /// `next` into the row before, see `RowView::decode_into`.
    pub(crate) fn next_into(&mut self, row: &mut Vec<Value>, keep: &[bool]) -> Option<i64> {
        match self {
            MatchedRows::Encoded(rows) => {
                let (pk, view) = rows.next_view()?;
                view.decode_into(row, keep);
                Some(pk)
            }
            MatchedRows::Decoded(rows) => {
                let (pk, mut new) = rows.next()?;
                if row.len() == new.len() {
                    for i in (0..new.len()).filter(|&i| keep[i]) {
                        new[i] = std::mem::replace(&mut row[i], Value::Null);
                    }
                }
                *row = new;
                Some(pk)
            }
        }
    }
}

impl From<Vec<(i64, Vec<Value>)>> for MatchedRows {
    fn from(rows: Vec<(i64, Vec<Value>)>) -> Self {
        MatchedRows::Decoded(rows.into_iter())
    }
}

impl Iterator for MatchedRows {
    type Item = (i64, Vec<Value>);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            MatchedRows::Decoded(rows) => rows.next(),
            MatchedRows::Encoded(rows) => rows.next(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = match self {
            MatchedRows::Decoded(rows) => rows.len(),
            MatchedRows::Encoded(rows) => rows.rows.len() - rows.next,
        };
        (left, Some(left))
    }
}

impl ExactSizeIterator for MatchedRows {}

/// Encoded rows in one buffer.
pub(crate) struct EncodedRows {
    schema: Arc<dovetail_common::TableSchema>,
    bytes: Vec<u8>,
    /// Primary key and end in `bytes` of each row.
    rows: Vec<(i64, usize)>,
    next: usize,
}

impl EncodedRows {
    fn new(schema: Arc<dovetail_common::TableSchema>) -> Self {
        Self { schema, bytes: Vec::new(), rows: Vec::new(), next: 0 }
    }

    /// `row` must be valid for the schema.
    fn push(&mut self, key: [u8; 8], row: &[u8]) {
        self.bytes.extend_from_slice(row);
        self.rows.push((decode_i64_key(&key), self.bytes.len()));
    }

    fn next_view(&mut self) -> Option<(i64, RowView<'_>)> {
        let &(pk, end) = self.rows.get(self.next)?;
        let start = self.next.checked_sub(1).map_or(0, |previous| self.rows[previous].1);
        self.next += 1;
        let view = RowView::new(&self.bytes[start..end], &self.schema).expect("the row was read before");
        Some((pk, view))
    }

    fn next(&mut self) -> Option<(i64, Vec<Value>)> {
        self.next_view().map(|(pk, view)| (pk, view.decode_all()))
    }
}
