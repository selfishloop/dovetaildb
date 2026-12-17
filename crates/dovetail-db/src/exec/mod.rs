pub mod expr;
pub mod hash_join;
pub mod pipeline;
pub mod tvf;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering as AtomicOrdering;

use dovetail_common::{ColumnDef, DataType, DovetailError, Result, TableId, Value};
use dovetail_sql::{
    parse_sql, AlterTableOp, BinaryOp, CreateIndexStmt, CreateTableStmt, DeleteStmt, Expr,
    IndexMethod, IndexTarget, InsertStmt, Literal, SelectItem, SelectStmt, SetOpKind, Statement,
    TableFactor, TableRef, UpdateStmt,
};
use dovetail_storage::RowView;
use dovetail_txn::Snapshot;

use crate::exec::expr::{
    bind_expr, cast_value, compare_values, eval_bound, is_truthy, BoundExpr, RowLayout,
};
use crate::exec::hash_join::{execute_join, flatten_and, FxHashMap, HashKey};
use crate::exec::tvf::{
    bind_expr_with_subqueries, eval_expr_with_correlated_subqueries, eval_json_tvf,
    execute_lateral_tvf_join, has_correlated_subquery,
};
use crate::{Database, TableEntry};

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

/// Reusable prepared SQL statement holding the pre-parsed AST (zero re-lexing/re-parsing!).
#[derive(Debug, Clone)]
pub struct PreparedStatement {
    pub sql: String,
    pub stmt: Statement,
}

impl Database {
    /// Parses and prepares a SQL statement once for fast repeated execution with `$1`/`?` bindings.
    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        let stmt = parse_sql(sql)?;
        Ok(PreparedStatement {
            sql: sql.to_owned(),
            stmt,
        })
    }

    /// Parses and executes a SQL statement immediately (autocommit).
    pub fn execute_sql(&self, sql: &str) -> Result<QueryResult> {
        self.execute_sql_params(sql, &[])
    }

    /// Parses and executes a parameterized SQL statement with `$1`/`?` bindings.
    pub fn execute_sql_params(&self, sql: &str, params: &[Value]) -> Result<QueryResult> {
        let stmt = parse_sql(sql)?;
        self.execute_stmt(&stmt, params)
    }

    /// Executes a pre-parsed `PreparedStatement` with parameters (zero lex/parse overhead!).
    pub fn execute_prepared(
        &self,
        prepared: &PreparedStatement,
        params: &[Value],
    ) -> Result<QueryResult> {
        self.execute_stmt(&prepared.stmt, params)
    }

    pub fn execute_stmt(&self, stmt: &Statement, params: &[Value]) -> Result<QueryResult> {
        match stmt {
            Statement::CreateTable(ct) => self.exec_create_table(ct),
            Statement::DropTable { name, if_exists } => self.exec_drop_table(name, *if_exists),
            Statement::AlterTable { name, op } => self.exec_alter_table(name, op),
            Statement::CreateIndex(ci) => self.exec_create_index(ci),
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
            Statement::Begin | Statement::Commit | Statement::Rollback => {
                Ok(QueryResult::empty(0))
            }
            Statement::Explain(inner) => self.exec_explain(inner, params),
        }
    }

    fn exec_create_table(&self, ct: &CreateTableStmt) -> Result<QueryResult> {
        if self.table_id(&ct.name).is_some() {
            if ct.if_not_exists {
                return Ok(QueryResult::empty(0));
            }
            return Err(DovetailError::InvalidSchema(format!(
                "Table '{}' already exists",
                ct.name
            )));
        }
        let pk_col = ct
            .columns
            .iter()
            .position(|c| c.primary_key)
            .unwrap_or(0);
        let auto_inc_col = ct.columns.iter().position(|c| c.auto_increment);
        let unique_cols: Vec<usize> = ct
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.unique && !c.primary_key)
            .map(|(i, _)| i)
            .collect();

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

        let cols: Vec<ColumnDef> = ct
            .columns
            .iter()
            .map(|c| ColumnDef::new(c.name.clone(), c.data_type, c.nullable))
            .collect();
        self.create_table_with_constraints(
            ct.name.clone(),
            cols,
            pk_col,
            auto_inc_col,
            defaults,
            unique_cols,
        )?;
        Ok(QueryResult::empty(0))
    }

    fn exec_alter_table(&self, table_name: &str, op: &AlterTableOp) -> Result<QueryResult> {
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
                )?;
            }
            AlterTableOp::DropColumn(col_name) => {
                self.alter_table_drop_column(table_name, col_name)?;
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
        match (&ci.method, &ci.target) {
            (IndexMethod::Fts, IndexTarget::Column(col_name)) => {
                let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
                })?;
                self.create_fts_index(tid, ci.name.clone(), col_idx)?;
            }
            (IndexMethod::Fts, _) => {
                return Err(DovetailError::InvalidSchema(
                    "FTS index requires a single TEXT column".into(),
                ));
            }
            (IndexMethod::Gin, IndexTarget::Column(col_name)) => {
                let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
                })?;
                self.create_json_gin_index(tid, ci.name.clone(), col_idx)?;
            }
            (_, IndexTarget::JsonPathExpr { column, path }) => {
                let col_idx = entry.schema.column_index(column).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", column))
                })?;
                self.create_json_path_index(tid, ci.name.clone(), col_idx, path)?;
            }
            (IndexMethod::BTree, IndexTarget::Column(col_name)) => {
                let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
                })?;
                if entry.schema.columns[col_idx].data_type == DataType::Jsonb {
                    self.create_json_gin_index(tid, ci.name.clone(), col_idx)?;
                } else {
                    self.create_scalar_index(tid, ci.name.clone(), col_idx)?;
                }
            }
        }
        Ok(QueryResult::empty(0))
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

        let mut batch: Vec<(i64, Vec<Value>)> = Vec::with_capacity(ins.values.len());
        for row_exprs in &ins.values {
            // Seed row with column DEFAULTs first (NULL where no default specified)
            let mut row_vals: Vec<Value> = entry
                .constraints
                .defaults
                .iter()
                .map(|d| d.clone().unwrap_or(Value::Null))
                .collect();
            for (pos, e) in row_exprs.iter().enumerate() {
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
                let bound = bind_expr(e, &empty_layout, params)?;
                let raw_val = eval_bound(&bound, &[], &self.json_dict)?;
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

            // Populate SERIAL / AUTO_INCREMENT column automatically if omitted or NULL!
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

            let pk = match row_vals[schema.primary_key_col] {
                Value::Int64(id) => id,
                _ => {
                    return Err(DovetailError::InvalidArgument(
                        "Primary key must be an integer (BIGINT/INTEGER)".into(),
                    ));
                }
            };
            self.enforce_unique_constraints(&entry, pk, &row_vals)?;
            batch.push((pk, row_vals));
        }

        // Also detect duplicate UNIQUE values within the same multi-row INSERT batch!
        if !entry.constraints.unique_cols.is_empty() && batch.len() > 1 {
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
        }

        let affected = batch.len() as u64;
        if batch.len() == 1 {
            self.put_row_i64(tid, batch[0].0, &batch[0].1)?;
        } else {
            self.insert_batch_i64(tid, &batch)?;
        }
        Ok(QueryResult::empty(affected))
    }

    fn exec_update(&self, upd: &UpdateStmt, params: &[Value]) -> Result<QueryResult> {
        let tid = self.table_id(&upd.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", upd.table_name))
        })?;
        let entry = self.get_table(tid)?;
        let layout = RowLayout::from_schema(&upd.table_name, &entry.schema);
        let snap = self.txn_mgr.read_only_snapshot();

        let matched = self.scan_table_rows_with_filter(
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

        let mut updated_batch = Vec::with_capacity(matched.len());
        for mut row in matched {
            for (col_idx, dt, be) in &bound_assigns {
                let raw = eval_bound(be, &row, &self.json_dict)?;
                row[*col_idx] = if matches!(raw, Value::Null) {
                    Value::Null
                } else if raw.data_type() == Some(*dt) {
                    raw
                } else {
                    cast_value(raw, *dt, &self.json_dict)?
                };
            }
            let pk = match row[entry.schema.primary_key_col] {
                Value::Int64(id) => id,
                _ => continue,
            };
            self.enforce_unique_constraints(&entry, pk, &row)?;
            updated_batch.push((pk, row));
        }

        let affected = updated_batch.len() as u64;
        if !updated_batch.is_empty() {
            self.insert_batch_i64(tid, &updated_batch)?;
        }
        Ok(QueryResult::empty(affected))
    }

    fn exec_delete(&self, del: &DeleteStmt, params: &[Value]) -> Result<QueryResult> {
        let tid = self.table_id(&del.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", del.table_name))
        })?;
        let entry = self.get_table(tid)?;
        let layout = RowLayout::from_schema(&del.table_name, &entry.schema);
        let snap = self.txn_mgr.read_only_snapshot();

        let matched = self.scan_table_rows_with_filter(
            tid,
            &entry,
            &layout,
            del.where_clause.as_ref(),
            params,
            &snap,
        )?;

        let mut deleted = 0u64;
        for row in matched {
            if let Value::Int64(pk) = row[entry.schema.primary_key_col] {
                if self.delete_row_i64(tid, pk)? {
                    deleted += 1;
                }
            }
        }
        Ok(QueryResult::empty(deleted))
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
            if let Some((idx_name, q)) =
                try_match_scalar_btree_index(w, entry, from.effective_name(), params)
            {
                return format!("Scalar B+Tree IndexScan({}.{} [{:?}])", tbl_name, idx_name, q);
            }
            if let Some((idx_name, val)) =
                try_match_json_expr_index(w, entry, from.effective_name(), params)
            {
                return format!(
                    "JSON Expression B+Tree IndexScan({}.{} = '{}')",
                    tbl_name, idx_name, val
                );
            }
            if let Some((idx_name, _)) =
                try_match_json_gin_index(w, entry, from.effective_name(), params)
            {
                return format!("JSON GIN Inverted Path IndexScan({}.{})", tbl_name, idx_name);
            }
            if let Some((idx_name, _, _)) =
                try_match_fts_index(w, entry, from.effective_name(), params)
            {
                return format!("FTS Inverted IndexScan({}.{})", tbl_name, idx_name);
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
            || sel.order_by.len() != 1
            || !sel.order_by[0].desc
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

        let (mut scored, _) = idx.lookup_fts(&fts_q)?;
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

        // Index-only fast path if selecting ONLY the primary key column and no active explicit txns!
        let pk_name = &entry.schema.columns[entry.schema.primary_key_col].name;
        if sel.projection.len() == 1 && !self.txn_mgr.has_active_txns() {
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
            if let Some(row) = self.get_row_i64_at_snapshot(tid, pk, snap)? {
                top_rows.push(row);
            }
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
        let snap = self.txn_mgr.read_only_snapshot();
        self.exec_select_at_snapshot(sel, params, &snap)
    }

    pub(crate) fn exec_select_at_snapshot(
        &self,
        sel: &SelectStmt,
        params: &[Value],
        snap: &Snapshot,
    ) -> Result<QueryResult> {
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
        // 1. Materialize any CTEs (`WITH ...`) sequentially so later CTEs can reference earlier ones!
        let mut ctes = outer_ctes.clone();
        for cte in &sel.ctes {
            let res = self.exec_select_with_ctes(&cte.query, params, snap, &ctes)?;
            ctes.insert(cte.name.to_ascii_lowercase(), res);
        }

        // 2. Projection-only query without FROM (e.g. `SELECT 1 + 2, jsonb('{"a":1}') ->> 'a'`)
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

                let (next_layout, next_rows) = execute_join(
                    join.join_type,
                    &cur_layout,
                    cur_rows,
                    &r_layout,
                    r_rows,
                    join.on.as_ref(),
                    params,
                    &self.json_dict,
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

            // Aggregation / GROUP BY vs Normal Projection
            let is_agg = !sel.group_by.is_empty() || has_aggregates(&sel.projection);
            if is_agg {
                self.exec_hash_aggregate(sel, &cur_layout, &cur_rows, params)?
            } else {
                self.exec_projection_with_subqueries(sel, &cur_layout, &cur_rows, params, snap, &ctes)?
            }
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

        // ORDER BY
        if !sel.order_by.is_empty() {
            let mut sort_specs: Vec<(usize, bool)> = Vec::with_capacity(sel.order_by.len());
            for ob in &sel.order_by {
                let idx = match &ob.expr {
                    Expr::Column { table: None, name } => out_cols
                        .iter()
                        .position(|c| c.eq_ignore_ascii_case(name))
                        .ok_or_else(|| {
                            DovetailError::InvalidArgument(format!(
                                "ORDER BY column '{}' must appear in SELECT projection",
                                name
                            ))
                        })?,
                    Expr::Column {
                        table: Some(_),
                        name,
                    } => out_cols
                        .iter()
                        .position(|c| c.eq_ignore_ascii_case(name))
                        .unwrap_or(0),
                    Expr::Literal(Literal::Int(pos)) if *pos >= 1 => (*pos as usize) - 1,
                    other => {
                        let name = expr_default_name(other);
                        out_cols
                            .iter()
                            .position(|c| c.eq_ignore_ascii_case(&name))
                            .unwrap_or(0)
                    }
                };
                sort_specs.push((idx, ob.desc));
            }
            out_rows.sort_by(|a, b| {
                for &(idx, desc) in &sort_specs {
                    let ord = compare_values(&a[idx], &b[idx]).unwrap_or(Ordering::Equal);
                    if ord != Ordering::Equal {
                        return if desc { ord.reverse() } else { ord };
                    }
                }
                Ordering::Equal
            });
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
    fn load_table_factor(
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
                        rows.retain(|r| {
                            matches!(eval_bound(&b, r, &self.json_dict), Ok(v) if is_truthy(&v))
                        });
                    }
                    return Ok((layout, rows, rest));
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
                    rows.retain(|r| {
                        matches!(eval_bound(&b, r, &self.json_dict), Ok(v) if is_truthy(&v))
                    });
                }
                Ok((layout, rows, rest))
            }
            TableFactor::TableFunction {
                name, args, alias, ..
            } => {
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
                let (cols, mut rows) = eval_json_tvf(name, &arg_val, &self.json_dict)?;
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
                    rows.retain(|r| {
                        matches!(eval_bound(&b, r, &self.json_dict), Ok(v) if is_truthy(&v))
                    });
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
        let mut out_cols = Vec::new();
        let mut bound_projs: Vec<BoundExpr> = Vec::new();

        for item in &sel.projection {
            match item {
                SelectItem::Wildcard => {
                    for (idx, (_, cname)) in layout.columns.iter().enumerate() {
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
                    bound_projs.push(bind_expr_with_subqueries(
                        self, expr, layout, params, snap, ctes,
                    )?);
                }
            }
        }

        let mut out_rows = Vec::with_capacity(rows.len());
        for row in rows {
            let mut projected = Vec::with_capacity(bound_projs.len());
            for bp in &bound_projs {
                projected.push(eval_bound(bp, row, &self.json_dict)?);
            }
            out_rows.push(projected);
        }
        Ok((out_cols, out_rows))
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

            // 2. General Scalar B+Tree Secondary Index Scan (`=`, `BETWEEN`, `>=`, `<=`, `>`, `<`)!
            if let Some((idx_name, scalar_q)) =
                try_match_scalar_btree_index(w, entry, alias, params)
            {
                let idx_opt = entry.json_indexes.read().unwrap().get(&idx_name).cloned();
                if let Some(idx) = idx_opt {
                    let pks = match scalar_q {
                        ScalarIndexQuery::EqStr(s) => idx.lookup_expr_str(&s)?,
                        ScalarIndexQuery::EqI64(n) => idx.lookup_expr_i64(n)?,
                        ScalarIndexQuery::EqBool(b) => idx.lookup_bool(b)?,
                        ScalarIndexQuery::RangeI64(lo, hi) => idx.range_scan_i64(lo, hi)?,
                    };
                    let bound = bind_expr(w, layout, params)?;
                    let mut rows = Vec::with_capacity(pks.len());
                    for pk in pks {
                        if let Some(row) = self.get_row_i64_at_snapshot(tid, pk, snap)? {
                            if is_truthy(&eval_bound(&bound, &row, &self.json_dict)?) {
                                rows.push(row);
                            }
                        }
                    }
                    return Ok(rows);
                }
            }

            // 3. JSON Expression B+Tree Index Scan: `WHERE doc ->> '$.path' = 'val'`!
            if let Some((idx_name, val)) = try_match_json_expr_index(w, entry, alias, params) {
                let pks = self.query_json_path_eq_str(tid, &idx_name, &val)?;
                let bound = bind_expr(w, layout, params)?;
                let mut rows = Vec::with_capacity(pks.len());
                for pk in pks {
                    if let Some(row) = self.get_row_i64_at_snapshot(tid, pk, snap)? {
                        if is_truthy(&eval_bound(&bound, &row, &self.json_dict)?) {
                            rows.push(row);
                        }
                    }
                }
                return Ok(rows);
            }

            // 3. JSON GIN Inverted Path Index Scan: `WHERE doc @> '{...}'` or `WHERE doc ? 'key'`!
            if let Some((idx_name, gin_q)) = try_match_json_gin_index(w, entry, alias, params) {
                let pks = match gin_q {
                    GinQueryKind::Contains(probe) => {
                        self.query_json_contains_gin(tid, &idx_name, &probe)?
                    }
                    GinQueryKind::KeyExists(key) => {
                        self.query_json_key_exists_gin(tid, &idx_name, &key)?
                    }
                };
                let bound = bind_expr(w, layout, params)?;
                let mut rows = Vec::with_capacity(pks.len());
                for pk in pks {
                    if let Some(row) = self.get_row_i64_at_snapshot(tid, pk, snap)? {
                        if is_truthy(&eval_bound(&bound, &row, &self.json_dict)?) {
                            rows.push(row);
                        }
                    }
                }
                return Ok(rows);
            }

            // 4. Full-Text Search (FTS) Inverted B+Tree Index Scan: `WHERE body @@ 'query'` or `fts_match(body, 'query')`!
            if let Some((idx_name, fts_q, has_extra_conjuncts)) =
                try_match_fts_index(w, entry, alias, params)
            {
                let idx_opt = entry.json_indexes.read().unwrap().get(&idx_name).cloned();
                if let Some(idx) = idx_opt {
                    let (scored_pks, needs_phrase_recheck) = idx.lookup_fts(&fts_q)?;
                    let need_eval = has_extra_conjuncts || needs_phrase_recheck;
                    let bound = if need_eval {
                        Some(bind_expr(w, layout, params)?)
                    } else {
                        None
                    };
                    let mut rows = Vec::with_capacity(scored_pks.len());
                    for (pk, _score) in scored_pks {
                        if let Some(row) = self.get_row_i64_at_snapshot(tid, pk, snap)? {
                            if let Some(ref bf) = bound {
                                if is_truthy(&eval_bound(bf, &row, &self.json_dict)?) {
                                    rows.push(row);
                                }
                            } else {
                                rows.push(row);
                            }
                        }
                    }
                    return Ok(rows);
                }
            }
        }

        // 4. Full MVCC Leaf Scan with late materialization for simple i64 filter predicates!
        let bound_filter = match where_expr {
            Some(w) => Some(bind_expr(w, layout, params)?),
            None => None,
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

        entry.tree.scan_range(None, None, |k, bytes| {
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
                            if matches!(eval_bound(bf, &row, &self.json_dict), Ok(v) if is_truthy(&v)) {
                                out.push(row);
                            }
                        } else {
                            out.push(row);
                        }
                    }
                } else {
                    fallback_keys.push(k.to_vec());
                }
            }
            true
        })?;
        drop(vis);

        for k in fallback_keys {
            if let Some(old_bytes) =
                self.version_store
                    .find_visible(tid, &k, snap, &self.txn_mgr)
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
        let mut bound_groups = Vec::with_capacity(sel.group_by.len());
        for g in &sel.group_by {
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

        for row in rows {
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
                let val = match &spec.arg {
                    Some(b_arg) => eval_bound(b_arg, row, &self.json_dict)?,
                    None => Value::Int64(1), // COUNT(*)
                };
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
            let agg_vals: Vec<Value> = bucket.accs.iter().map(AggAcc::finalize).collect();
            if let Some(having) = &sel.having {
                let hv = eval_agg_expr(
                    having,
                    layout,
                    &bucket.sample_row,
                    &agg_specs,
                    &agg_vals,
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
}

struct AggSpec {
    ast_key: Expr,
    kind: AggKind,
    distinct: bool,
    arg: Option<BoundExpr>,
}

pub(crate) struct AggAcc {
    inner: AggAccInner,
    seen: Option<HashSet<HashKey>>,
}

enum AggAccInner {
    Count(i64),
    Sum { int_sum: i64, float_sum: f64, is_float: bool, has_val: bool },
    Avg { sum: f64, count: u64 },
    Min(Option<Value>),
    Max(Option<Value>),
}

impl AggAcc {
    pub(crate) fn new(kind: AggKind, distinct: bool) -> Self {
        let inner = match kind {
            AggKind::Count => AggAccInner::Count(0),
            AggKind::Sum => AggAccInner::Sum {
                int_sum: 0,
                float_sum: 0.0,
                is_float: false,
                has_val: false,
            },
            AggKind::Avg => AggAccInner::Avg { sum: 0.0, count: 0 },
            AggKind::Min => AggAccInner::Min(None),
            AggKind::Max => AggAccInner::Max(None),
        };
        Self {
            inner,
            seen: if distinct { Some(HashSet::new()) } else { None },
        }
    }

    #[inline]
    pub(crate) fn update(&mut self, v: &Value) {
        if matches!(v, Value::Null) {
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
                is_float,
                has_val,
            } => {
                *has_val = true;
                match v {
                    Value::Int64(n) => {
                        if *is_float {
                            *float_sum += *n as f64;
                        } else {
                            *int_sum += *n;
                        }
                    }
                    Value::Float64(f) => {
                        if !*is_float {
                            *float_sum = *int_sum as f64;
                            *is_float = true;
                        }
                        *float_sum += *f;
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
        }
    }

    pub(crate) fn finalize(&self) -> Value {
        match &self.inner {
            AggAccInner::Count(c) => Value::Int64(*c),
            AggAccInner::Sum {
                int_sum,
                float_sum,
                is_float,
                has_val,
            } => {
                if !*has_val {
                    Value::Null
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
        Expr::Function { name, args, .. } => {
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
        } => {
            if let Some(kind) = agg_kind_of(name) {
                if !out.iter().any(|s| s.ast_key == *e) {
                    let arg = if args.len() == 1
                        && !matches!(&args[0], Expr::Column { table: None, name } if name == "*")
                    {
                        Some(bind_expr(&args[0], layout, params)?)
                    } else {
                        None
                    };
                    out.push(AggSpec {
                        ast_key: e.clone(),
                        kind,
                        distinct: *distinct,
                        arg,
                    });
                }
                return Ok(());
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

fn eval_agg_expr(
    e: &Expr,
    layout: &RowLayout,
    sample_row: &[Value],
    specs: &[AggSpec],
    agg_vals: &[Value],
    params: &[Value],
    dict: &dovetail_json::JsonKeyDict,
) -> Result<Value> {
    if let Some(pos) = specs.iter().position(|s| s.ast_key == *e) {
        return Ok(agg_vals[pos].clone());
    }
    match e {
        Expr::BinaryOp { left, op, right } => {
            let lv = eval_agg_expr(left, layout, sample_row, specs, agg_vals, params, dict)?;
            let rv = eval_agg_expr(right, layout, sample_row, specs, agg_vals, params, dict)?;
            let b = BoundExpr::Binary {
                left: Box::new(BoundExpr::Literal(lv)),
                op: *op,
                right: Box::new(BoundExpr::Literal(rv)),
            };
            eval_bound(&b, &[], dict)
        }
        Expr::Cast { expr, data_type } => {
            let v = eval_agg_expr(expr, layout, sample_row, specs, agg_vals, params, dict)?;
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

fn try_extract_pk_eq(
    w: &Expr,
    entry: &TableEntry,
    alias: &str,
    params: &[Value],
) -> Option<i64> {
    let pk_name = &entry.schema.columns[entry.schema.primary_key_col].name;
    let mut conjuncts = Vec::new();
    flatten_and(w, &mut conjuncts);
    for c in conjuncts {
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
enum ScalarIndexQuery {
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

fn try_match_scalar_btree_index(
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
                    DataType::Int64 | DataType::Timestamp => {
                        if let Some(n) = eval_const_i64(rhs_expr, params) {
                            return Some((idx.name.clone(), ScalarIndexQuery::EqI64(n)));
                        }
                    }
                    DataType::Bool => {
                        if let Some(b) = eval_const_bool(rhs_expr, params) {
                            return Some((idx.name.clone(), ScalarIndexQuery::EqBool(b)));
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
        let col_def = &entry.schema.columns[idx.json_col_idx];
        if !matches!(col_def.data_type, DataType::Int64 | DataType::Timestamp) {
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
                Expr::BinaryOp { left, op, right } if matches_col(left, alias, col_name) => {
                    if let Some(v) = eval_const_i64(right, params) {
                        match op {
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
    for c in conjuncts {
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
                if let Some(path_str) = eval_const_str(path_expr, params) {
                    for idx in indexes.values() {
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
    for c in conjuncts {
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
    for c in conjuncts {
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
