use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};
use std::sync::Arc;

use dovetail_common::{DataType, Result, Value, ValueRef};
use dovetail_sql::{BinaryOp, Expr, Literal, SelectItem, SelectStmt, Statement, TableFactor};
use dovetail_storage::{BTreeScanCursor, RowView};
use dovetail_txn::Snapshot;

use crate::exec::expr::{
    bind_expr, compare_order_by_values, eval_bound, is_truthy, BoundExpr, RowLayout,
};
use crate::exec::hash_join::{FxHashMap, HashKey};
use crate::exec::{
    agg_kind_of, expr_default_name, has_aggregates, try_extract_pk_eq,
    try_match_composite_btree_index, try_match_fts_index, try_match_json_expr_index,
    try_match_json_gin_index, try_match_scalar_btree_index, where_covered_by_i64_range, AggAcc,
    AggKind, PreparedStatement, QueryResult,
};
use crate::{Database, TableEntry};

// ============================================================================
// Helper predicates & detectors
// ============================================================================

#[derive(Clone)]
enum FastRowPred {
    I64Cmp { col: usize, op: BinaryOp, rhs: i64 },
    /// Zero-copy binary DJB `@>` containment against a pre-parsed literal needle!
    JsonContains { col: usize, needle_djb: Arc<Vec<u8>> },
}

impl FastRowPred {
    fn from_bound(
        bf: &BoundExpr,
        entry: &TableEntry,
        dict: &dovetail_json::JsonKeyDict,
    ) -> Option<Self> {
        let BoundExpr::Binary { left, op, right } = bf else {
            return None;
        };
        if *op == BinaryOp::JsonContains {
            if let (BoundExpr::Column(c), BoundExpr::Literal(lit)) =
                (left.as_ref(), right.as_ref())
            {
                if matches!(
                    entry.schema.columns[*c].data_type,
                    DataType::Jsonb | DataType::Array
                ) {
                    let needle = match lit {
                        Value::Jsonb(b) | Value::Array(b) => b.clone(),
                        Value::Text(s) => dovetail_json::parse_json_to_djb(s, dict).ok()?,
                        _ => return None,
                    };
                    dovetail_json::DjbRef::new(&needle).ok()?;
                    return Some(FastRowPred::JsonContains {
                        col: *c,
                        needle_djb: Arc::new(needle),
                    });
                }
            }
            return None;
        }
        if !matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
        ) {
            return None;
        }
        match (left.as_ref(), right.as_ref()) {
            (BoundExpr::Column(c), BoundExpr::Literal(Value::Int64(v)))
                if entry.schema.columns[*c].data_type == DataType::Int64 =>
            {
                Some(FastRowPred::I64Cmp {
                    col: *c,
                    op: *op,
                    rhs: *v,
                })
            }
            (BoundExpr::Literal(Value::Int64(v)), BoundExpr::Column(c))
                if entry.schema.columns[*c].data_type == DataType::Int64 =>
            {
                let flipped = match op {
                    BinaryOp::Lt => BinaryOp::Gt,
                    BinaryOp::Le => BinaryOp::Ge,
                    BinaryOp::Gt => BinaryOp::Lt,
                    BinaryOp::Ge => BinaryOp::Le,
                    other => *other,
                };
                Some(FastRowPred::I64Cmp {
                    col: *c,
                    op: flipped,
                    rhs: *v,
                })
            }
            _ => None,
        }
    }

    #[inline]
    fn eval_view(&self, view: &RowView<'_>) -> bool {
        match self {
            FastRowPred::I64Cmp { col, op, rhs } => match view.get_i64(*col) {
                Some(lhs) => match op {
                    BinaryOp::Eq => lhs == *rhs,
                    BinaryOp::Ne => lhs != *rhs,
                    BinaryOp::Lt => lhs < *rhs,
                    BinaryOp::Le => lhs <= *rhs,
                    BinaryOp::Gt => lhs > *rhs,
                    BinaryOp::Ge => lhs >= *rhs,
                    _ => false,
                },
                None => false,
            },
            FastRowPred::JsonContains { col, needle_djb } => {
                let Some(lb) = view.get_bytes(*col) else {
                    return false;
                };
                let (Ok(ld), Ok(rd)) = (
                    dovetail_json::DjbRef::new(lb),
                    dovetail_json::DjbRef::new(needle_djb.as_slice()),
                ) else {
                    return false;
                };
                dovetail_json::op_contains(ld, rd)
            }
        }
    }
}

fn expr_has_subquery(e: &Expr) -> bool {
    match e {
        Expr::ScalarSubquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        Expr::UnaryOp { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            expr_has_subquery(expr)
        }
        Expr::BinaryOp { left, right, .. } => expr_has_subquery(left) || expr_has_subquery(right),
        Expr::Between {
            expr, low, high, ..
        } => expr_has_subquery(expr) || expr_has_subquery(low) || expr_has_subquery(high),
        Expr::InList { expr, list, .. } => {
            expr_has_subquery(expr) || list.iter().any(expr_has_subquery)
        }
        Expr::Like { expr, pattern, .. } => {
            expr_has_subquery(expr) || expr_has_subquery(pattern)
        }
        Expr::Function { args, filter, .. } => {
            args.iter().any(expr_has_subquery)
                || filter.as_deref().map_or(false, expr_has_subquery)
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand.as_deref().map_or(false, expr_has_subquery)
                || when_then
                    .iter()
                    .any(|(w, t)| expr_has_subquery(w) || expr_has_subquery(t))
                || else_expr.as_deref().map_or(false, expr_has_subquery)
        }
        _ => false,
    }
}

fn where_has_index_fastpath(
    w: &Expr,
    entry: &TableEntry,
    alias: &str,
    params: &[Value],
) -> bool {
    if try_extract_pk_eq(w, entry, alias, params).is_some() {
        return true;
    }
    if entry.json_indexes.read().unwrap().is_empty() {
        return false;
    }
    try_match_composite_btree_index(w, entry, alias, params).is_some()
        || try_match_scalar_btree_index(w, entry, alias, params).is_some()
        || try_match_json_expr_index(w, entry, alias, params).is_some()
        || try_match_json_gin_index(w, entry, alias, params).is_some()
        || try_match_fts_index(w, entry, alias, params).is_some()
}

// ============================================================================
// Pull-Based B+Tree Streaming Plan & Cursor (O(1) memory, 1 leaf page at a time)
// ============================================================================

enum StreamProjection {
    /// Direct column extraction from `RowView` (skips unselected columns completely!).
    DirectCols(Vec<usize>),
    /// General expression evaluation over decoded row.
    Exprs(Vec<BoundExpr>),
}

pub(crate) struct BTreeStreamState {
    entry: Arc<TableEntry>,
    snapshot: Snapshot,
    btree_cursor: BTreeScanCursor,
    pk_start: Option<[u8; 8]>,
    pk_end: Option<[u8; 8]>,
    fast_pred: Option<FastRowPred>,
    bound_filter: Option<BoundExpr>,
    projection: StreamProjection,
    offset_remaining: usize,
    limit_remaining: Option<usize>,
    buffer: VecDeque<Vec<Value>>,
    exhausted: bool,
}

impl BTreeStreamState {
    pub(crate) fn try_prepare(
        db: &Database,
        sel: &SelectStmt,
        params: &[Value],
        snap: &Snapshot,
    ) -> Result<Option<(Vec<String>, Self)>> {
        if !sel.ctes.is_empty()
            || sel.distinct
            || !sel.distinct_on.is_empty()
            || !sel.joins.is_empty()
            || !sel.group_by.is_empty()
            || sel.grouping_sets.is_some()
            || sel.having.is_some()
            || sel.set_op.is_some()
            || has_aggregates(&sel.projection)
            || crate::exec::window::has_window_functions(&sel.projection)
        {
            return Ok(None);
        }

        let Some(TableFactor::Table { name, alias }) = sel.from.as_ref() else {
            return Ok(None);
        };
        let Some(tid) = db.table_id(name) else {
            return Ok(None);
        };
        let entry = db.get_table(tid)?;
        let eff_alias = alias.as_deref().unwrap_or(name.as_str());
        let pk_col_name = &entry.schema.columns[entry.schema.primary_key_col].name;

        // ORDER BY must be empty or strictly `ORDER BY <pk> ASC` (matches B+Tree leaf order).
        if !sel.order_by.is_empty() {
            if sel.order_by.len() != 1 || entry.constraints.synthetic_pk {
                return Ok(None);
            }
            let ob = &sel.order_by[0];
            if ob.desc {
                return Ok(None);
            }
            let is_pk = match &ob.expr {
                Expr::Column { table: None, name: cn } => cn.eq_ignore_ascii_case(pk_col_name),
                Expr::Column {
                    table: Some(t),
                    name: cn,
                } => {
                    (t.eq_ignore_ascii_case(eff_alias) || t.eq_ignore_ascii_case(name))
                        && cn.eq_ignore_ascii_case(pk_col_name)
                }
                _ => false,
            };
            if !is_pk {
                return Ok(None);
            }
        }

        // Check WHERE clause: reject subqueries or index-accelerated predicates.
        if let Some(ref w) = sel.where_clause {
            if expr_has_subquery(w) || where_has_index_fastpath(w, &entry, eff_alias, params) {
                return Ok(None);
            }
        }

        // Check projection for subqueries.
        for item in &sel.projection {
            if let SelectItem::Expr { expr, .. } = item {
                if expr_has_subquery(expr) {
                    return Ok(None);
                }
            }
        }

        // Copies all names, which short queries on columns need not pay for.
        let layout = std::cell::LazyCell::new(|| RowLayout::from_schema(eff_alias, &entry.schema));
        let pk_range = sel
            .where_clause
            .as_ref()
            .and_then(|w| super::try_extract_pk_range(w, &entry, eff_alias, params));
        let (pk_start, pk_end, pk_exact) = match pk_range {
            Some((s, e, exact)) => (s, e, exact),
            None => (None, None, false),
        };
        let bound_filter = if pk_exact {
            None
        } else {
            match &sel.where_clause {
                Some(w) => Some(bind_expr(w, &layout, params)?),
                None => None,
            }
        };
        let fast_pred = bound_filter
            .as_ref()
            .and_then(|bf| FastRowPred::from_bound(bf, &entry, &db.json_dict));

        // Try direct column projection first (fast path for `SELECT *` and `SELECT a, b`).
        let mut out_cols = Vec::new();
        let mut direct_indices = Vec::new();
        let mut all_direct = true;
        for item in &sel.projection {
            match item {
                SelectItem::Wildcard => {
                    for (ci, c) in entry.schema.columns.iter().enumerate() {
                        out_cols.push(c.name.clone());
                        direct_indices.push(ci);
                    }
                }
                SelectItem::QualifiedWildcard(q)
                    if q.eq_ignore_ascii_case(eff_alias) || q.eq_ignore_ascii_case(name) =>
                {
                    for (ci, c) in entry.schema.columns.iter().enumerate() {
                        out_cols.push(c.name.clone());
                        direct_indices.push(ci);
                    }
                }
                SelectItem::Expr {
                    expr: Expr::Column { table, name: cn },
                    alias: col_alias,
                } => {
                    if let Some(t) = table {
                        if !t.eq_ignore_ascii_case(eff_alias) && !t.eq_ignore_ascii_case(name) {
                            all_direct = false;
                            break;
                        }
                    }
                    if let Some(ci) = entry.schema.column_index(cn) {
                        out_cols.push(
                            col_alias
                                .clone()
                                .unwrap_or_else(|| entry.schema.columns[ci].name.clone()),
                        );
                        direct_indices.push(ci);
                    } else {
                        all_direct = false;
                        break;
                    }
                }
                _ => {
                    all_direct = false;
                    break;
                }
            }
        }

        let projection = if all_direct {
            StreamProjection::DirectCols(direct_indices)
        } else {
            out_cols.clear();
            let mut exprs = Vec::new();
            for item in &sel.projection {
                match item {
                    SelectItem::Wildcard => {
                        for (ci, c) in entry.schema.columns.iter().enumerate() {
                            out_cols.push(c.name.clone());
                            exprs.push(BoundExpr::Column(ci));
                        }
                    }
                    SelectItem::QualifiedWildcard(q) => {
                        for (ci, (ta, cn)) in layout.columns.iter().enumerate() {
                            if ta.eq_ignore_ascii_case(q) {
                                out_cols.push(cn.clone());
                                exprs.push(BoundExpr::Column(ci));
                            }
                        }
                    }
                    SelectItem::Expr { expr, alias } => {
                        out_cols.push(alias.clone().unwrap_or_else(|| expr_default_name(expr)));
                        exprs.push(bind_expr(expr, &layout, params)?);
                    }
                }
            }
            StreamProjection::Exprs(exprs)
        };

        let empty_range = match (pk_start, pk_end) {
            (Some(s), Some(e)) => s >= e,
            _ => false,
        };
        let exhausted = sel.limit == Some(0) || empty_range;
        let btree_cursor = BTreeScanCursor::with_range(
            pk_start.as_ref().map(|k| k.as_slice()),
            pk_end.as_ref().map(|k| k.as_slice()),
        );
        Ok(Some((
            out_cols,
            Self {
                entry,
                snapshot: snap.clone(),
                btree_cursor,
                pk_start,
                pk_end,
                fast_pred,
                bound_filter,
                projection,
                offset_remaining: sel.offset.unwrap_or(0),
                limit_remaining: sel.limit,
                buffer: VecDeque::new(),
                exhausted,
            },
        )))
    }

    #[inline]
    fn project_from_view(
        fast_pred: Option<&FastRowPred>,
        bound_filter: Option<&BoundExpr>,
        projection: &StreamProjection,
        view: &RowView<'_>,
        db: &Database,
    ) -> Result<Option<Vec<Value>>> {
        if let Some(fp) = fast_pred {
            if !fp.eval_view(view) {
                return Ok(None);
            }
            return Self::emit_projected_from_view(projection, view, db).map(Some);
        }

        if let Some(bf) = bound_filter {
            let full_row = view.decode_all();
            if !is_truthy(&eval_bound(bf, &full_row, &db.json_dict)?) {
                return Ok(None);
            }
            return Self::emit_projected_from_row(projection, &full_row, db).map(Some);
        }

        Self::emit_projected_from_view(projection, view, db).map(Some)
    }

    #[inline]
    fn emit_projected_from_view(
        projection: &StreamProjection,
        view: &RowView<'_>,
        db: &Database,
    ) -> Result<Vec<Value>> {
        match projection {
            StreamProjection::DirectCols(cols) => {
                let mut out = Vec::with_capacity(cols.len());
                for &ci in cols {
                    out.push(view.get_value(ci).to_owned());
                }
                Ok(out)
            }
            StreamProjection::Exprs(exprs) => {
                let full_row = view.decode_all();
                let mut out = Vec::with_capacity(exprs.len());
                for e in exprs {
                    out.push(eval_bound(e, &full_row, &db.json_dict)?);
                }
                Ok(out)
            }
        }
    }

    #[inline]
    fn emit_projected_from_row(
        projection: &StreamProjection,
        full_row: &[Value],
        db: &Database,
    ) -> Result<Vec<Value>> {
        match projection {
            StreamProjection::DirectCols(cols) => {
                let mut out = Vec::with_capacity(cols.len());
                for &ci in cols {
                    out.push(full_row[ci].clone());
                }
                Ok(out)
            }
            StreamProjection::Exprs(exprs) => {
                let mut out = Vec::with_capacity(exprs.len());
                for e in exprs {
                    out.push(eval_bound(e, full_row, &db.json_dict)?);
                }
                Ok(out)
            }
        }
    }

    /// Reads 1 leaf page at a time (~100-150 rows, ~20 KiB) until at least 1 row is buffered or EOF.
    fn refill(&mut self, db: &Database) -> Result<()> {
        let _op = db.ops.enter();
        // `ALTER TABLE` may have changed the row layout since the cursor was opened.
        let current = db.get_table(self.entry.schema.table_id)?;
        if !Arc::ptr_eq(&current, &self.entry) {
            return Err(dovetail_common::DovetailError::TxnAborted(format!(
                "Table '{}' was altered while a cursor was reading it",
                self.entry.schema.name
            )));
        }
        let schema = self.entry.schema.clone();
        while self.buffer.is_empty() && !self.exhausted {
            dovetail_common::check_query_canceled()?;
            if self.btree_cursor.done || self.limit_remaining == Some(0) {
                self.exhausted = true;
                break;
            }

            enum LeafSlotItem {
                Projected(Vec<Value>),
                FallbackKey(Vec<u8>),
            }
            let wanted = self.limit_remaining.map(|l| l.saturating_add(self.offset_remaining));
            let mut page_items: Vec<LeafSlotItem> = Vec::with_capacity(wanted.unwrap_or(140).min(140));
            let mut scan_err: Option<dovetail_common::DovetailError> = None;
            let fast_only_no_fallback =
                !db.txn_mgr.has_active_txns() && self.limit_remaining.is_some();
            let mut budget = wanted;

            {
                let vis = db.txn_mgr.visibility_guard();
                let snap = &self.snapshot;
                let tree = self.entry.tree.clone();
                let fast_pred = self.fast_pred.as_ref();
                let bound_filter = self.bound_filter.as_ref();
                let projection = &self.projection;
                let btree_cursor = &mut self.btree_cursor;
                tree.scan_next_chunk(btree_cursor, 1, |k, bytes| {
                    if let Ok(view) = RowView::new(bytes, &schema) {
                        if vis.is_visible(view.xmin(), view.xmax(), snap) {
                            match Self::project_from_view(
                                fast_pred,
                                bound_filter,
                                projection,
                                &view,
                                db,
                            ) {
                                Ok(Some(proj)) => {
                                    page_items.push(LeafSlotItem::Projected(proj));
                                    if fast_only_no_fallback {
                                        if let Some(ref mut rem) = budget {
                                            *rem = rem.saturating_sub(1);
                                            if *rem == 0 {
                                                return false;
                                            }
                                        }
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    scan_err = Some(e);
                                    return false;
                                }
                            }
                        } else if vis.may_have_older_version(view.xmin(), snap) {
                            page_items.push(LeafSlotItem::FallbackKey(k.to_vec()));
                        }
                    }
                    true
                })?;
            }

            if let Some(e) = scan_err {
                return Err(e);
            }

            self.buffer.reserve(page_items.len());
            for item in page_items {
                if self.limit_remaining == Some(0) {
                    self.exhausted = true;
                    break;
                }
                let maybe_row = match item {
                    LeafSlotItem::Projected(r) => Some(r),
                    LeafSlotItem::FallbackKey(k) => {
                        if let Some(old_bytes) = db.find_older_version(&self.entry, &k, &self.snapshot)? {
                            if let Ok(view) = RowView::new(&old_bytes, &schema) {
                                Self::project_from_view(
                                    self.fast_pred.as_ref(),
                                    self.bound_filter.as_ref(),
                                    &self.projection,
                                    &view,
                                    db,
                                )?
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }
                };
                if let Some(row) = maybe_row {
                    if self.offset_remaining > 0 {
                        self.offset_remaining -= 1;
                        continue;
                    }
                    if let Some(ref mut rem) = self.limit_remaining {
                        if *rem == 0 {
                            self.exhausted = true;
                            break;
                        }
                        *rem -= 1;
                    }
                    self.buffer.push_back(row);
                }
            }

            if self.btree_cursor.done || self.limit_remaining == Some(0) {
                self.exhausted = true;
            }
        }
        Ok(())
    }

    fn next_row(&mut self, db: &Database) -> Result<Option<Vec<Value>>> {
        if self.buffer.is_empty() && !self.exhausted {
            self.refill(db)?;
        }
        Ok(self.buffer.pop_front())
    }
}

// ============================================================================
// Public Owned Pull-Based Streaming Cursor (`SqlRowCursor`)
// ============================================================================

enum CursorKind {
    Streaming {
        db: Arc<Database>,
        state: Box<BTreeStreamState>,
        /// If this streaming cursor registered its own MVCC reader txn (autocommit), release on Drop/EOF.
        owned_reader_txn: Option<dovetail_common::TxnId>,
    },
    Materialized {
        rows: std::vec::IntoIter<Vec<Value>>,
        rows_affected: u64,
    },
}

/// Pull-based SQL cursor yielding rows in bounded O(1) memory for streaming table scans,
/// and transparently wrapping materialized results for complex queries/DML/DDL.
pub struct SqlRowCursor {
    columns: Vec<String>,
    kind: CursorKind,
}

impl Drop for SqlRowCursor {
    fn drop(&mut self) {
        if let CursorKind::Streaming {
            db,
            owned_reader_txn,
            ..
        } = &mut self.kind
        {
            if let Some(tid) = owned_reader_txn.take() {
                db.txn_mgr.end_read_only(tid);
            }
        }
    }
}

impl SqlRowCursor {
    pub(crate) fn from_result(res: QueryResult) -> Self {
        Self {
            columns: res.columns,
            kind: CursorKind::Materialized {
                rows: res.rows.into_iter(),
                rows_affected: res.rows_affected,
            },
        }
    }

    pub(crate) fn from_stream(
        db: Arc<Database>,
        columns: Vec<String>,
        state: BTreeStreamState,
        owned_reader_txn: Option<dovetail_common::TxnId>,
    ) -> Self {
        Self {
            columns,
            kind: CursorKind::Streaming {
                db,
                state: Box::new(state),
                owned_reader_txn,
            },
        }
    }

    #[inline]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    #[inline]
    pub fn rows_affected(&self) -> u64 {
        match &self.kind {
            CursorKind::Streaming { .. } => 0,
            CursorKind::Materialized { rows_affected, .. } => *rows_affected,
        }
    }

    #[inline]
    pub fn is_streaming(&self) -> bool {
        matches!(self.kind, CursorKind::Streaming { .. })
    }

    /// Pulls the next row from disk (1 leaf page buffered at a time in streaming mode).
    pub fn next_row(&mut self) -> Result<Option<Vec<Value>>> {
        match &mut self.kind {
            CursorKind::Streaming {
                db,
                state,
                owned_reader_txn,
            } => {
                let res = state.next_row(db)?;
                if res.is_none() {
                    if let Some(tid) = owned_reader_txn.take() {
                        db.txn_mgr.end_read_only(tid);
                    }
                }
                Ok(res)
            }
            CursorKind::Materialized { rows, .. } => Ok(rows.next()),
        }
    }

    /// Pulls up to `max_rows` rows (`0` means pull up to a reasonable chunk of 256 rows).
    pub fn next_chunk(&mut self, max_rows: usize) -> Result<Vec<Vec<Value>>> {
        let cap = if max_rows == 0 { 256 } else { max_rows.min(4096) };
        let mut out = Vec::with_capacity(cap.min(256));
        while out.len() < cap {
            match self.next_row()? {
                Some(r) => out.push(r),
                None => break,
            }
        }
        Ok(out)
    }
}

// ============================================================================
// Fast Path D: Streaming LIMIT/OFFSET early-stop inside `execute_sql`
// ============================================================================

/// When a single-table SELECT has `LIMIT N` (with no non-PK ORDER BY / aggregates / joins),
/// streams ONLY `OFFSET + LIMIT` rows from the B+Tree instead of materializing the whole table!
pub(crate) fn try_exec_streaming_limit_select(
    db: &Database,
    sel: &SelectStmt,
    params: &[Value],
    snap: &Snapshot,
) -> Result<Option<QueryResult>> {
    if sel.limit.is_none() {
        return Ok(None);
    }
    let Some((cols, mut state)) = BTreeStreamState::try_prepare(db, sel, params, snap)? else {
        return Ok(None);
    };
    let cap = sel.limit.unwrap_or(0).min(4096);
    let mut rows = Vec::with_capacity(cap);
    while let Some(r) = state.next_row(db)? {
        rows.push(r);
    }
    Ok(Some(QueryResult {
        columns: cols,
        rows,
        rows_affected: 0,
    }))
}

// ============================================================================
// Fast Path E: Bounded O(K) Zero-Alloc Streaming Top-K (`ORDER BY ... LIMIT K`)
// ============================================================================

#[derive(Clone, Copy)]
enum FastSortAtom {
    Null,
    I64(i64),
    F64(f64),
}

#[inline]
fn cmp_fast_atom(a: FastSortAtom, b: FastSortAtom, desc: bool, nulls_first: Option<bool>) -> Ordering {
    match (a, b) {
        (FastSortAtom::Null, FastSortAtom::Null) => Ordering::Equal,
        (FastSortAtom::Null, _) => {
            if nulls_first.unwrap_or(!desc) {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, FastSortAtom::Null) => {
            if nulls_first.unwrap_or(!desc) {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (FastSortAtom::I64(x), FastSortAtom::I64(y)) => {
            let ord = x.cmp(&y);
            if desc { ord.reverse() } else { ord }
        }
        (FastSortAtom::F64(x), FastSortAtom::F64(y)) => {
            let ord = x.total_cmp(&y);
            if desc { ord.reverse() } else { ord }
        }
        _ => Ordering::Equal,
    }
}

#[derive(Clone, Copy)]
struct FastKeySpec {
    col: usize,
    is_f64: bool,
    desc: bool,
    nulls_first: Option<bool>,
}

struct FastTopKItem {
    keys: [FastSortAtom; 4],
    specs: [FastKeySpec; 4],
    nkeys: usize,
    seq: u64,
    row: Vec<Value>,
}

impl FastTopKItem {
    #[inline]
    fn cmp_order(&self, other: &Self) -> Ordering {
        for i in 0..self.nkeys {
            let sp = self.specs[i];
            let ord = cmp_fast_atom(self.keys[i], other.keys[i], sp.desc, sp.nulls_first);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        self.seq.cmp(&other.seq)
    }
}

impl PartialEq for FastTopKItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_order(other) == Ordering::Equal
    }
}
impl Eq for FastTopKItem {}
impl PartialOrd for FastTopKItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
// Max-heap keeps the WORST (largest in sort order) item at the top so we can pop it in O(log K)!
impl Ord for FastTopKItem {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_order(other)
    }
}

/// Streams single-table `SELECT ... ORDER BY ... LIMIT K [OFFSET M]` using a bounded O(K) max-heap
/// instead of materializing and sorting all N table rows in RAM!
pub(crate) fn try_exec_streaming_topk_select(
    db: &Database,
    sel: &SelectStmt,
    params: &[Value],
    snap: &Snapshot,
) -> Result<Option<QueryResult>> {
    let Some(lim) = sel.limit else {
        return Ok(None);
    };
    let offset = sel.offset.unwrap_or(0);
    let top_k = lim.saturating_add(offset);
    if top_k == 0 || top_k > 65_536 || sel.order_by.is_empty() {
        return Ok(None);
    }
    if !sel.ctes.is_empty()
        || sel.distinct
        || !sel.distinct_on.is_empty()
        || !sel.joins.is_empty()
        || !sel.group_by.is_empty()
        || sel.grouping_sets.is_some()
        || sel.having.is_some()
        || sel.set_op.is_some()
        || has_aggregates(&sel.projection)
        || crate::exec::window::has_window_functions(&sel.projection)
    {
        return Ok(None);
    }

    let Some(TableFactor::Table { name, alias }) = sel.from.as_ref() else {
        return Ok(None);
    };
    let Some(tid) = db.table_id(name) else {
        return Ok(None);
    };
    let entry = db.get_table(tid)?;
    let eff_alias = alias.as_deref().unwrap_or(name.as_str());

    if let Some(ref w) = sel.where_clause {
        if expr_has_subquery(w) || where_has_index_fastpath(w, &entry, eff_alias, params) {
            return Ok(None);
        }
    }
    for item in &sel.projection {
        if let SelectItem::Expr { expr, .. } = item {
            if expr_has_subquery(expr) {
                return Ok(None);
            }
        }
    }
    if sel.order_by.iter().any(|ob| expr_has_subquery(&ob.expr)) {
        return Ok(None);
    }

    let layout = RowLayout::from_schema(eff_alias, &entry.schema);
    let bound_filter = match &sel.where_clause {
        Some(w) => Some(bind_expr(w, &layout, params)?),
        None => None,
    };
    let fast_pred = bound_filter
        .as_ref()
        .and_then(|bf| FastRowPred::from_bound(bf, &entry, &db.json_dict));
    let pk_range = sel
        .where_clause
        .as_ref()
        .and_then(|w| super::try_extract_pk_range(w, &entry, eff_alias, params));
    let (pk_start, pk_end) = match &pk_range {
        Some((s, e, _)) => (
            s.as_ref().map(|k| k.as_slice()),
            e.as_ref().map(|k| k.as_slice()),
        ),
        None => (None, None),
    };

    // Resolve projection (direct columns fast path or bound expressions)
    let mut out_cols = Vec::new();
    let mut direct_indices = Vec::new();
    let mut all_direct = true;
    for item in &sel.projection {
        match item {
            SelectItem::Wildcard => {
                for (ci, c) in entry.schema.columns.iter().enumerate() {
                    out_cols.push(c.name.clone());
                    direct_indices.push(ci);
                }
            }
            SelectItem::QualifiedWildcard(q)
                if q.eq_ignore_ascii_case(eff_alias) || q.eq_ignore_ascii_case(name) =>
            {
                for (ci, c) in entry.schema.columns.iter().enumerate() {
                    out_cols.push(c.name.clone());
                    direct_indices.push(ci);
                }
            }
            SelectItem::Expr {
                expr: Expr::Column { table, name: cn },
                alias: col_alias,
            } => {
                if let Some(t) = table {
                    if !t.eq_ignore_ascii_case(eff_alias) && !t.eq_ignore_ascii_case(name) {
                        all_direct = false;
                        break;
                    }
                }
                if let Some(ci) = entry.schema.column_index(cn) {
                    out_cols.push(
                        col_alias
                            .clone()
                            .unwrap_or_else(|| entry.schema.columns[ci].name.clone()),
                    );
                    direct_indices.push(ci);
                } else {
                    all_direct = false;
                    break;
                }
            }
            _ => {
                all_direct = false;
                break;
            }
        }
    }

    // Ultra-fast zero-alloc path: <= 4 direct Int64/Float64 ORDER BY keys + direct column projection!
    if all_direct
        && sel.order_by.len() <= 4
        && (bound_filter.is_none() || fast_pred.is_some())
    {
        let mut specs = [FastKeySpec {
            col: 0,
            is_f64: false,
            desc: false,
            nulls_first: None,
        }; 4];
        let mut nkeys = 0usize;
        let mut all_num_keys = true;

        for ob in &sel.order_by {
            let resolved_col = match &ob.expr {
                Expr::Column { table, name: cn } => {
                    // Check projected aliases first, then table columns
                    if table.is_none() {
                        if let Some(pos) = out_cols.iter().position(|c| c.eq_ignore_ascii_case(cn)) {
                            Some(direct_indices[pos])
                        } else {
                            entry.schema.column_index(cn)
                        }
                    } else {
                        layout.resolve(table.as_deref(), cn).ok()
                    }
                }
                Expr::Literal(Literal::Int(pos)) if *pos >= 1 => {
                    direct_indices.get((*pos as usize) - 1).copied()
                }
                _ => None,
            };
            let Some(ci) = resolved_col else {
                all_num_keys = false;
                break;
            };
            let dt = entry.schema.columns[ci].data_type;
            if !matches!(dt, DataType::Int64 | DataType::Float64) {
                all_num_keys = false;
                break;
            }
            specs[nkeys] = FastKeySpec {
                col: ci,
                is_f64: dt == DataType::Float64,
                desc: ob.desc,
                nulls_first: ob.nulls_first,
            };
            nkeys += 1;
        }

        if all_num_keys && nkeys > 0 {
            let schema = &entry.schema;
            let mut heap: BinaryHeap<FastTopKItem> = BinaryHeap::with_capacity(top_k + 1);
            let mut seq = 0u64;
            let mut fallback_keys: Vec<Vec<u8>> = Vec::new();

            let consider_view = |view: &RowView<'_>,
                                 heap: &mut BinaryHeap<FastTopKItem>,
                                 seq: &mut u64| {
                if let Some(ref fp) = fast_pred {
                    if !fp.eval_view(view) {
                        return;
                    }
                }
                let mut keys = [FastSortAtom::Null; 4];
                for i in 0..nkeys {
                    let sp = specs[i];
                    keys[i] = if sp.is_f64 {
                        match view.get_f64(sp.col) {
                            Some(v) => FastSortAtom::F64(v),
                            None => FastSortAtom::Null,
                        }
                    } else {
                        match view.get_i64(sp.col) {
                            Some(v) => FastSortAtom::I64(v),
                            None => FastSortAtom::Null,
                        }
                    };
                }
                let cur_seq = *seq;
                *seq += 1;

                // Reject 99.99%+ of rows in O(1) with ZERO heap allocations!
                if heap.len() == top_k {
                    if let Some(worst) = heap.peek() {
                        let mut ord = Ordering::Equal;
                        for i in 0..nkeys {
                            let sp = specs[i];
                            ord = cmp_fast_atom(keys[i], worst.keys[i], sp.desc, sp.nulls_first);
                            if ord != Ordering::Equal {
                                break;
                            }
                        }
                        if ord == Ordering::Equal {
                            ord = cur_seq.cmp(&worst.seq);
                        }
                        if ord != Ordering::Less {
                            return;
                        }
                    }
                }

                let mut row = Vec::with_capacity(direct_indices.len());
                for &ci in &direct_indices {
                    row.push(view.get_value(ci).to_owned());
                }
                heap.push(FastTopKItem {
                    keys,
                    specs,
                    nkeys,
                    seq: cur_seq,
                    row,
                });
                if heap.len() > top_k {
                    heap.pop();
                }
            };

            {
                let vis = db.txn_mgr.visibility_guard();
                let mut cancel_tick = 0u32;
                let mut canceled = false;
                entry.tree.scan_range(pk_start, pk_end, |k, bytes| {
                    cancel_tick = cancel_tick.wrapping_add(1);
                    if (cancel_tick & 1023) == 0 && dovetail_common::check_query_canceled().is_err() {
                        canceled = true;
                        return false;
                    }
                    if let Ok(view) = RowView::new(bytes, schema) {
                        if vis.is_visible(view.xmin(), view.xmax(), snap) {
                            consider_view(&view, &mut heap, &mut seq);
                        } else if vis.may_have_older_version(view.xmin(), snap) {
                            fallback_keys.push(k.to_vec());
                        }
                    }
                    true
                })?;
                if canceled {
                    return Err(dovetail_common::DovetailError::QueryCanceled);
                }
            }
            for k in fallback_keys {
                if let Some(old_bytes) =
                    db.find_older_version(&entry, &k, snap)?
                {
                    if let Ok(view) = RowView::new(&old_bytes, schema) {
                        consider_view(&view, &mut heap, &mut seq);
                    }
                }
            }

            let sorted = heap.into_sorted_vec();
            let rows: Vec<Vec<Value>> = sorted
                .into_iter()
                .skip(offset)
                .take(lim)
                .map(|it| it.row)
                .collect();
            return Ok(Some(QueryResult {
                columns: out_cols,
                rows,
                rows_affected: 0,
            }));
        }
    }

    Ok(None)
}

// ============================================================================
// Fast Path C: Zero-Materialization Streaming Single-Table Aggregates + GROUP BY
// ============================================================================

// ============================================================================
// Bounded-RAM K-Way External Merge-Sort + Late Materialization (Single Table)
// ============================================================================

/// Max entries held in memory per sorted run before spilling to a temp file (~4.2 MiB/run).
const EXT_SORT_RUN_ENTRIES: usize = 65_536;

static EXT_SORT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct ExtSortSpillFile {
    path: std::path::PathBuf,
    file: std::fs::File,
    runs: Vec<(u64, usize)>, // (byte_offset, entry_count)
}

impl ExtSortSpillFile {
    fn create() -> std::io::Result<Self> {
        let seq = EXT_SORT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "dovetail_extsort_{}_{}.tmp",
            std::process::id(),
            seq
        ));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)?;
        Ok(Self {
            path,
            file,
            runs: Vec::new(),
        })
    }

    fn append_run(&mut self, entries: &[ExtSortEntry], nkeys: usize) -> std::io::Result<()> {
        use std::io::{BufWriter, Seek, SeekFrom, Write};
        let off = self.file.seek(SeekFrom::End(0))?;
        let mut w = BufWriter::with_capacity(64 * 1024, &self.file);
        for e in entries {
            for i in 0..nkeys {
                match e.keys[i] {
                    FastSortAtom::Null => w.write_all(&[0u8])?,
                    FastSortAtom::I64(v) => {
                        w.write_all(&[1u8])?;
                        w.write_all(&v.to_le_bytes())?;
                    }
                    FastSortAtom::F64(v) => {
                        w.write_all(&[2u8])?;
                        w.write_all(&v.to_le_bytes())?;
                    }
                }
            }
            w.write_all(&e.pk.to_le_bytes())?;
            w.write_all(&e.seq.to_le_bytes())?;
        }
        w.flush()?;
        self.runs.push((off, entries.len()));
        Ok(())
    }
}

impl Drop for ExtSortSpillFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Clone, Copy)]
struct ExtSortEntry {
    keys: [FastSortAtom; 4],
    pk: i64,
    seq: u64,
}

#[inline]
fn cmp_ext_entry(a: &ExtSortEntry, b: &ExtSortEntry, specs: &[FastKeySpec; 4], nkeys: usize) -> Ordering {
    for i in 0..nkeys {
        let sp = specs[i];
        let ord = cmp_fast_atom(a.keys[i], b.keys[i], sp.desc, sp.nulls_first);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.seq.cmp(&b.seq)
}

struct ExtRunReader {
    reader: std::io::BufReader<std::fs::File>,
    remaining: usize,
    nkeys: usize,
}

impl ExtRunReader {
    fn open(path: &std::path::Path, offset: u64, count: usize, nkeys: usize) -> std::io::Result<Self> {
        use std::io::{BufReader, Seek, SeekFrom};
        let mut f = std::fs::File::open(path)?;
        f.seek(SeekFrom::Start(offset))?;
        Ok(Self {
            reader: BufReader::with_capacity(16 * 1024, f),
            remaining: count,
            nkeys,
        })
    }

    fn next_entry(&mut self) -> std::io::Result<Option<ExtSortEntry>> {
        use std::io::Read;
        if self.remaining == 0 {
            return Ok(None);
        }
        self.remaining -= 1;
        let mut keys = [FastSortAtom::Null; 4];
        let mut tag = [0u8; 1];
        let mut b8 = [0u8; 8];
        for i in 0..self.nkeys {
            self.reader.read_exact(&mut tag)?;
            keys[i] = match tag[0] {
                0 => FastSortAtom::Null,
                1 => {
                    self.reader.read_exact(&mut b8)?;
                    FastSortAtom::I64(i64::from_le_bytes(b8))
                }
                2 => {
                    self.reader.read_exact(&mut b8)?;
                    FastSortAtom::F64(f64::from_le_bytes(b8))
                }
                _ => FastSortAtom::Null,
            };
        }
        self.reader.read_exact(&mut b8)?;
        let pk = i64::from_le_bytes(b8);
        self.reader.read_exact(&mut b8)?;
        let seq = u64::from_le_bytes(b8);
        Ok(Some(ExtSortEntry { keys, pk, seq }))
    }
}

struct ExtMergeNode {
    entry: ExtSortEntry,
    run_idx: usize,
    specs: [FastKeySpec; 4],
    nkeys: usize,
}

impl PartialEq for ExtMergeNode {
    fn eq(&self, other: &Self) -> bool {
        cmp_ext_entry(&self.entry, &other.entry, &self.specs, self.nkeys) == Ordering::Equal
    }
}
impl Eq for ExtMergeNode {}
impl PartialOrd for ExtMergeNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
// Min-heap via reversed comparison so `BinaryHeap::pop` yields the smallest entry in sort order!
impl Ord for ExtMergeNode {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_ext_entry(&other.entry, &self.entry, &self.specs, self.nkeys)
    }
}

/// Bounded-RAM external merge-sort with late materialization for single-table `ORDER BY` queries
/// whose `LIMIT + OFFSET` exceeds Top-K heap size (or omits `LIMIT`). Spills sorted runs to a
/// temporary file whenever sort keys exceed ~4.2 MiB, keeping Peak RSS bounded while avoiding
/// decoding unreturned `TEXT`/`BLOB` columns!
pub(crate) fn try_exec_external_sort_single_table(
    db: &Database,
    sel: &SelectStmt,
    params: &[Value],
    snap: &Snapshot,
) -> Result<Option<QueryResult>> {
    if sel.order_by.is_empty() || sel.order_by.len() > 4 {
        return Ok(None);
    }
    if !sel.ctes.is_empty()
        || sel.distinct
        || !sel.distinct_on.is_empty()
        || !sel.joins.is_empty()
        || !sel.group_by.is_empty()
        || sel.grouping_sets.is_some()
        || sel.having.is_some()
        || sel.set_op.is_some()
        || has_aggregates(&sel.projection)
        || crate::exec::window::has_window_functions(&sel.projection)
    {
        return Ok(None);
    }

    let Some(TableFactor::Table { name, alias }) = sel.from.as_ref() else {
        return Ok(None);
    };
    let Some(tid) = db.table_id(name) else {
        return Ok(None);
    };
    let entry = db.get_table(tid)?;
    let eff_alias = alias.as_deref().unwrap_or(name.as_str());

    if let Some(ref w) = sel.where_clause {
        if expr_has_subquery(w) || where_has_index_fastpath(w, &entry, eff_alias, params) {
            return Ok(None);
        }
    }
    for item in &sel.projection {
        if let SelectItem::Expr { expr, .. } = item {
            if expr_has_subquery(expr) {
                return Ok(None);
            }
        }
    }
    if sel.order_by.iter().any(|ob| expr_has_subquery(&ob.expr)) {
        return Ok(None);
    }

    let layout = RowLayout::from_schema(eff_alias, &entry.schema);
    let bound_filter = match &sel.where_clause {
        Some(w) => Some(bind_expr(w, &layout, params)?),
        None => None,
    };
    let fast_pred = bound_filter
        .as_ref()
        .and_then(|bf| FastRowPred::from_bound(bf, &entry, &db.json_dict));
    let pk_range = sel
        .where_clause
        .as_ref()
        .and_then(|w| super::try_extract_pk_range(w, &entry, eff_alias, params));
    let (pk_start, pk_end) = match &pk_range {
        Some((s, e, _)) => (
            s.as_ref().map(|k| k.as_slice()),
            e.as_ref().map(|k| k.as_slice()),
        ),
        None => (None, None),
    };
    if bound_filter.is_some() && fast_pred.is_none() {
        return Ok(None);
    }

    // Require direct column projection so late materialization can fetch ONLY the final winning rows.
    let mut out_cols = Vec::new();
    let mut direct_indices = Vec::new();
    for item in &sel.projection {
        match item {
            SelectItem::Wildcard => {
                for (ci, c) in entry.schema.columns.iter().enumerate() {
                    out_cols.push(c.name.clone());
                    direct_indices.push(ci);
                }
            }
            SelectItem::QualifiedWildcard(q)
                if q.eq_ignore_ascii_case(eff_alias) || q.eq_ignore_ascii_case(name) =>
            {
                for (ci, c) in entry.schema.columns.iter().enumerate() {
                    out_cols.push(c.name.clone());
                    direct_indices.push(ci);
                }
            }
            SelectItem::Expr {
                expr: Expr::Column { table, name: cn },
                alias: col_alias,
            } => {
                if let Some(t) = table {
                    if !t.eq_ignore_ascii_case(eff_alias) && !t.eq_ignore_ascii_case(name) {
                        return Ok(None);
                    }
                }
                let Some(ci) = entry.schema.column_index(cn) else {
                    return Ok(None);
                };
                out_cols.push(
                    col_alias
                        .clone()
                        .unwrap_or_else(|| entry.schema.columns[ci].name.clone()),
                );
                direct_indices.push(ci);
            }
            _ => return Ok(None),
        }
    }

    let mut specs = [FastKeySpec {
        col: 0,
        is_f64: false,
        desc: false,
        nulls_first: None,
    }; 4];
    let mut nkeys = 0usize;
    for ob in &sel.order_by {
        let resolved_col = match &ob.expr {
            Expr::Column { table, name: cn } => {
                if table.is_none() {
                    if let Some(pos) = out_cols.iter().position(|c| c.eq_ignore_ascii_case(cn)) {
                        Some(direct_indices[pos])
                    } else {
                        entry.schema.column_index(cn)
                    }
                } else {
                    layout.resolve(table.as_deref(), cn).ok()
                }
            }
            Expr::Literal(Literal::Int(pos)) if *pos >= 1 => {
                direct_indices.get((*pos as usize) - 1).copied()
            }
            _ => None,
        };
        let Some(ci) = resolved_col else {
            return Ok(None);
        };
        let dt = entry.schema.columns[ci].data_type;
        if !matches!(dt, DataType::Int64 | DataType::Float64) {
            return Ok(None);
        }
        specs[nkeys] = FastKeySpec {
            col: ci,
            is_f64: dt == DataType::Float64,
            desc: ob.desc,
            nulls_first: ob.nulls_first,
        };
        nkeys += 1;
    }
    if nkeys == 0 {
        return Ok(None);
    }

    let offset = sel.offset.unwrap_or(0);
    let limit = sel.limit;
    if limit == Some(0) {
        return Ok(Some(QueryResult {
            columns: out_cols,
            rows: Vec::new(),
            rows_affected: 0,
        }));
    }

    let schema = &entry.schema;
    let mut run_buf: Vec<ExtSortEntry> = Vec::with_capacity(EXT_SORT_RUN_ENTRIES.min(16_384));
    let mut spill: Option<ExtSortSpillFile> = None;
    let mut fallback_keys: Vec<Vec<u8>> = Vec::new();
    let mut non_i64_key = false;
    let mut seq = 0u64;
    let mut io_err: Option<std::io::Error> = None;

    let flush_run = |run_buf: &mut Vec<ExtSortEntry>,
                     spill: &mut Option<ExtSortSpillFile>|
     -> std::io::Result<()> {
        if run_buf.is_empty() {
            return Ok(());
        }
        run_buf.sort_unstable_by(|a, b| cmp_ext_entry(a, b, &specs, nkeys));
        if spill.is_none() {
            *spill = Some(ExtSortSpillFile::create()?);
        }
        spill.as_mut().unwrap().append_run(run_buf, nkeys)?;
        run_buf.clear();
        Ok(())
    };

    {
        let vis = db.txn_mgr.visibility_guard();
        let mut cancel_tick = 0u32;
        let mut canceled = false;
        entry.tree.scan_range(pk_start, pk_end, |k, bytes| {
            cancel_tick = cancel_tick.wrapping_add(1);
            if (cancel_tick & 1023) == 0 && dovetail_common::check_query_canceled().is_err() {
                canceled = true;
                return false;
            }
            if k.len() != 8 {
                non_i64_key = true;
                return false;
            }
            if let Ok(view) = RowView::new(bytes, schema) {
                if vis.is_visible(view.xmin(), view.xmax(), snap) {
                    if let Some(ref fp) = fast_pred {
                        if !fp.eval_view(&view) {
                            return true;
                        }
                    }
                    let mut keys = [FastSortAtom::Null; 4];
                    for i in 0..nkeys {
                        let sp = specs[i];
                        keys[i] = if sp.is_f64 {
                            match view.get_f64(sp.col) {
                                Some(v) => FastSortAtom::F64(v),
                                None => FastSortAtom::Null,
                            }
                        } else {
                            match view.get_i64(sp.col) {
                                Some(v) => FastSortAtom::I64(v),
                                None => FastSortAtom::Null,
                            }
                        };
                    }
                    let pk = dovetail_storage::decode_i64_key(k);
                    run_buf.push(ExtSortEntry { keys, pk, seq });
                    seq += 1;
                    if run_buf.len() >= EXT_SORT_RUN_ENTRIES {
                        if let Err(e) = flush_run(&mut run_buf, &mut spill) {
                            io_err = Some(e);
                            return false;
                        }
                    }
                } else if vis.may_have_older_version(view.xmin(), snap) {
                    fallback_keys.push(k.to_vec());
                }
            }
            true
        })?;
        if canceled {
            return Err(dovetail_common::DovetailError::QueryCanceled);
        }
    }
    if non_i64_key {
        return Ok(None);
    }
    if let Some(e) = io_err {
        return Err(e.into());
    }

    for k in fallback_keys {
        if k.len() != 8 {
            return Ok(None);
        }
        if let Some(old_bytes) = db.find_older_version(&entry, &k, snap)? {
            if let Ok(view) = RowView::new(&old_bytes, schema) {
                if let Some(ref fp) = fast_pred {
                    if !fp.eval_view(&view) {
                        continue;
                    }
                }
                let mut keys = [FastSortAtom::Null; 4];
                for i in 0..nkeys {
                    let sp = specs[i];
                    keys[i] = if sp.is_f64 {
                        match view.get_f64(sp.col) {
                            Some(v) => FastSortAtom::F64(v),
                            None => FastSortAtom::Null,
                        }
                    } else {
                        match view.get_i64(sp.col) {
                            Some(v) => FastSortAtom::I64(v),
                            None => FastSortAtom::Null,
                        }
                    };
                }
                let pk = dovetail_storage::decode_i64_key(&k);
                run_buf.push(ExtSortEntry { keys, pk, seq });
                seq += 1;
                if run_buf.len() >= EXT_SORT_RUN_ENTRIES {
                    flush_run(&mut run_buf, &mut spill)?;
                }
            }
        }
    }

    // Collect winning PKs in exact sorted order (applying OFFSET + LIMIT before late materialization!)
    let mut winning_pks: Vec<i64> = Vec::with_capacity(limit.unwrap_or(1024).min(65_536));
    if let Some(mut sp) = spill {
        if !run_buf.is_empty() {
            run_buf.sort_unstable_by(|a, b| cmp_ext_entry(a, b, &specs, nkeys));
            sp.append_run(&run_buf, nkeys)?;
        }
        // Release the 4.2 MiB run buffer BEFORE k-way merge!
        drop(run_buf);

        let mut readers: Vec<ExtRunReader> = Vec::with_capacity(sp.runs.len());
        let mut heap: BinaryHeap<ExtMergeNode> = BinaryHeap::with_capacity(sp.runs.len());
        for (ridx, &(off, cnt)) in sp.runs.iter().enumerate() {
            let mut rdr = ExtRunReader::open(&sp.path, off, cnt, nkeys)?;
            if let Some(first) = rdr.next_entry()? {
                heap.push(ExtMergeNode {
                    entry: first,
                    run_idx: ridx,
                    specs,
                    nkeys,
                });
            }
            readers.push(rdr);
        }

        let mut skipped = 0usize;
        while let Some(node) = heap.pop() {
            let ridx = node.run_idx;
            if let Some(next_e) = readers[ridx].next_entry()? {
                heap.push(ExtMergeNode {
                    entry: next_e,
                    run_idx: ridx,
                    specs,
                    nkeys,
                });
            }
            if skipped < offset {
                skipped += 1;
                continue;
            }
            winning_pks.push(node.entry.pk);
            if let Some(lim) = limit {
                if winning_pks.len() >= lim {
                    break;
                }
            }
        }
        drop(readers);
        drop(sp); // auto-deletes temporary spill file!
    } else {
        run_buf.sort_unstable_by(|a, b| cmp_ext_entry(a, b, &specs, nkeys));
        let slice = if offset >= run_buf.len() {
            &[][..]
        } else {
            let end = limit
                .map(|l| offset.saturating_add(l).min(run_buf.len()))
                .unwrap_or(run_buf.len());
            &run_buf[offset..end]
        };
        winning_pks.extend(slice.iter().map(|e| e.pk));
        drop(run_buf);
    }

    // Late materialization: fetch ONLY the projected columns of the final winning rows!
    let mut rows = Vec::with_capacity(winning_pks.len());
    for pk in winning_pks {
        if let Some(r) =
            db.get_projected_row_i64_at_snapshot(tid, &entry, pk, &direct_indices, snap)?
        {
            rows.push(r);
        }
    }

    Ok(Some(QueryResult {
        columns: out_cols,
        rows,
        rows_affected: 0,
    }))
}

#[derive(Clone, Copy)]
enum FastNumAggSpec {
    CountStar,
    CountCol(usize),
    SumI64(usize),
    SumF64(usize),
    AvgI64(usize),
    AvgF64(usize),
    MinI64(usize),
    MaxI64(usize),
    MinF64(usize),
    MaxF64(usize),
}

enum FastNumAcc {
    Count(i64),
    SumI64 { sum: i64, has_val: bool },
    SumF64 { sum: f64, has_val: bool },
    Avg { sum: f64, count: u64 },
    MinI64(Option<i64>),
    MaxI64(Option<i64>),
    MinF64(Option<f64>),
    MaxF64(Option<f64>),
}

impl FastNumAcc {
    fn from_spec(spec: FastNumAggSpec) -> Self {
        match spec {
            FastNumAggSpec::CountStar | FastNumAggSpec::CountCol(_) => FastNumAcc::Count(0),
            FastNumAggSpec::SumI64(_) => FastNumAcc::SumI64 {
                sum: 0,
                has_val: false,
            },
            FastNumAggSpec::SumF64(_) => FastNumAcc::SumF64 {
                sum: 0.0,
                has_val: false,
            },
            FastNumAggSpec::AvgI64(_) | FastNumAggSpec::AvgF64(_) => {
                FastNumAcc::Avg { sum: 0.0, count: 0 }
            }
            FastNumAggSpec::MinI64(_) => FastNumAcc::MinI64(None),
            FastNumAggSpec::MaxI64(_) => FastNumAcc::MaxI64(None),
            FastNumAggSpec::MinF64(_) => FastNumAcc::MinF64(None),
            FastNumAggSpec::MaxF64(_) => FastNumAcc::MaxF64(None),
        }
    }

    #[inline]
    fn update_view(&mut self, spec: FastNumAggSpec, view: &RowView<'_>) {
        match (self, spec) {
            (FastNumAcc::Count(c), FastNumAggSpec::CountStar) => *c += 1,
            (FastNumAcc::Count(c), FastNumAggSpec::CountCol(col)) => {
                if !view.is_null(col) {
                    *c += 1;
                }
            }
            (FastNumAcc::SumI64 { sum, has_val }, FastNumAggSpec::SumI64(col)) => {
                if let Some(v) = view.get_i64(col) {
                    *sum += v;
                    *has_val = true;
                }
            }
            (FastNumAcc::SumF64 { sum, has_val }, FastNumAggSpec::SumF64(col)) => {
                if let Some(v) = view.get_f64(col) {
                    *sum += v;
                    *has_val = true;
                }
            }
            (FastNumAcc::Avg { sum, count }, FastNumAggSpec::AvgI64(col)) => {
                if let Some(v) = view.get_i64(col) {
                    *sum += v as f64;
                    *count += 1;
                }
            }
            (FastNumAcc::Avg { sum, count }, FastNumAggSpec::AvgF64(col)) => {
                if let Some(v) = view.get_f64(col) {
                    *sum += v;
                    *count += 1;
                }
            }
            (FastNumAcc::MinI64(cur), FastNumAggSpec::MinI64(col)) => {
                if let Some(v) = view.get_i64(col) {
                    *cur = Some(match *cur {
                        Some(old) => old.min(v),
                        None => v,
                    });
                }
            }
            (FastNumAcc::MaxI64(cur), FastNumAggSpec::MaxI64(col)) => {
                if let Some(v) = view.get_i64(col) {
                    *cur = Some(match *cur {
                        Some(old) => old.max(v),
                        None => v,
                    });
                }
            }
            (FastNumAcc::MinF64(cur), FastNumAggSpec::MinF64(col)) => {
                if let Some(v) = view.get_f64(col) {
                    *cur = Some(match *cur {
                        Some(old) if old <= v => old,
                        _ => v,
                    });
                }
            }
            (FastNumAcc::MaxF64(cur), FastNumAggSpec::MaxF64(col)) => {
                if let Some(v) = view.get_f64(col) {
                    *cur = Some(match *cur {
                        Some(old) if old >= v => old,
                        _ => v,
                    });
                }
            }
            _ => {}
        }
    }

    fn finalize(&self) -> Value {
        match *self {
            FastNumAcc::Count(c) => Value::Int64(c),
            FastNumAcc::SumI64 { sum, has_val } => {
                if has_val { Value::Int64(sum) } else { Value::Null }
            }
            FastNumAcc::SumF64 { sum, has_val } => {
                if has_val { Value::Float64(sum) } else { Value::Null }
            }
            FastNumAcc::Avg { sum, count } => {
                if count == 0 {
                    Value::Null
                } else {
                    Value::Float64(sum / (count as f64))
                }
            }
            FastNumAcc::MinI64(v) | FastNumAcc::MaxI64(v) => v.map(Value::Int64).unwrap_or(Value::Null),
            FastNumAcc::MinF64(v) | FastNumAcc::MaxF64(v) => {
                v.map(Value::Float64).unwrap_or(Value::Null)
            }
        }
    }
}

/// Streams single-table aggregates (`COUNT/SUM/AVG/MIN/MAX/GROUP BY`) directly off 16 KiB
/// B+Tree leaf pages in O(#groups) RAM instead of materializing all table rows first!
pub(crate) fn try_exec_streaming_single_table_agg(
    db: &Database,
    sel: &SelectStmt,
    params: &[Value],
    snap: &Snapshot,
) -> Result<Option<QueryResult>> {
    if !sel.ctes.is_empty()
        || sel.distinct
        || !sel.distinct_on.is_empty()
        || !sel.joins.is_empty()
        || sel.grouping_sets.is_some()
        || sel.set_op.is_some()
        || crate::exec::window::has_window_functions(&sel.projection)
    {
        return Ok(None);
    }
    if sel.group_by.is_empty() && !has_aggregates(&sel.projection) {
        return Ok(None);
    }

    let Some(TableFactor::Table { name, alias }) = sel.from.as_ref() else {
        return Ok(None);
    };
    let Some(tid) = db.table_id(name) else {
        return Ok(None);
    };
    let entry = db.get_table(tid)?;
    let eff_alias = alias.as_deref().unwrap_or(name.as_str());

    // ---- Ultra-fast Covering Index-Only Scan for pure Int64 ScalarBTree range aggregates ----
    // Safe when zero active write txns & empty VersionStore (PostgreSQL Visibility-Map equivalent):
    // every entry `[0x01][val_be: 8B][pk_be: 8B]` in the non-partial ScalarBTree is committed & live!
    let settled = db.settled_indexes(snap);
    if sel.group_by.is_empty()
        && sel.having.is_none()
        && sel.order_by.is_empty()
        && settled.is_some()
    {
        if let Some(ref w) = sel.where_clause {
            if !expr_has_subquery(w) {
                let candidate_idx = {
                    let idxs = entry.json_indexes.read().unwrap();
                    idxs.values()
                        .find_map(|idx| {
                            if !matches!(idx.kind, crate::JsonIndexKind::ScalarBTree)
                                || idx.predicate.is_some()
                            {
                                return None;
                            }
                            let col_def = &entry.schema.columns[idx.json_col_idx];
                            if !matches!(
                                col_def.data_type,
                                DataType::Int64 | DataType::Timestamp | DataType::TimestampTz
                            ) {
                                return None;
                            }
                            let (lo, hi) =
                                where_covered_by_i64_range(w, eff_alias, &col_def.name, params)?;
                            Some((idx.clone(), idx.json_col_idx, lo, hi))
                        })
                };
                if let Some((idx, idx_col, lo, hi)) = candidate_idx {
                    let layout = RowLayout::from_schema(eff_alias, &entry.schema);
                    let mut out_cols = Vec::with_capacity(sel.projection.len());
                    let mut specs = Vec::with_capacity(sel.projection.len());
                    let mut all_covered = true;
                    for item in &sel.projection {
                        let SelectItem::Expr { expr, alias } = item else {
                            all_covered = false;
                            break;
                        };
                        let Expr::Function {
                            name: fname,
                            args,
                            distinct: false,
                            filter: None,
                            over: None,
                        } = expr
                        else {
                            all_covered = false;
                            break;
                        };
                        let Some(kind) = agg_kind_of(fname) else {
                            all_covered = false;
                            break;
                        };
                        let spec = if kind == AggKind::Count
                            && args.len() == 1
                            && matches!(&args[0], Expr::Column { table: None, name } if name == "*")
                        {
                            Some(FastNumAggSpec::CountStar)
                        } else if args.len() == 1 {
                            if let Expr::Column { table, name: cn } = &args[0] {
                                if layout.resolve(table.as_deref(), cn).ok() == Some(idx_col) {
                                    match kind {
                                        AggKind::Count => Some(FastNumAggSpec::CountCol(idx_col)),
                                        AggKind::Sum => Some(FastNumAggSpec::SumI64(idx_col)),
                                        AggKind::Avg => Some(FastNumAggSpec::AvgI64(idx_col)),
                                        AggKind::Min => Some(FastNumAggSpec::MinI64(idx_col)),
                                        AggKind::Max => Some(FastNumAggSpec::MaxI64(idx_col)),
                                        _ => None,
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let Some(s) = spec else {
                            all_covered = false;
                            break;
                        };
                        out_cols.push(alias.clone().unwrap_or_else(|| expr_default_name(expr)));
                        specs.push(s);
                    }
                    if all_covered && !specs.is_empty() {
                        let mut accs: Vec<FastNumAcc> =
                            specs.iter().map(|&s| FastNumAcc::from_spec(s)).collect();
                        let empty_range = match (lo, hi) {
                            (Some(a), Some(b)) => a > b,
                            _ => false,
                        };
                        if !empty_range {
                            idx.scan_range_i64_values(lo, hi, |val, _pk| {
                                for (acc, &spec) in accs.iter_mut().zip(specs.iter()) {
                                    match (acc, spec) {
                                        (FastNumAcc::Count(c), FastNumAggSpec::CountStar)
                                        | (FastNumAcc::Count(c), FastNumAggSpec::CountCol(_)) => {
                                            *c += 1;
                                        }
                                        (
                                            FastNumAcc::SumI64 { sum, has_val },
                                            FastNumAggSpec::SumI64(_),
                                        ) => {
                                            *sum = sum.wrapping_add(val);
                                            *has_val = true;
                                        }
                                        (
                                            FastNumAcc::Avg { sum, count },
                                            FastNumAggSpec::AvgI64(_),
                                        ) => {
                                            *sum += val as f64;
                                            *count += 1;
                                        }
                                        (FastNumAcc::MinI64(cur), FastNumAggSpec::MinI64(_)) => {
                                            *cur = Some(match *cur {
                                                Some(old) if old <= val => old,
                                                _ => val,
                                            });
                                        }
                                        (FastNumAcc::MaxI64(cur), FastNumAggSpec::MaxI64(_)) => {
                                            *cur = Some(match *cur {
                                                Some(old) if old >= val => old,
                                                _ => val,
                                            });
                                        }
                                        _ => {}
                                    }
                                }
                            })?;
                        }
                        if db.settled_indexes(snap) != settled {
                            return Ok(None); // Rows changed during the scan.
                        }
                        let mut out_rows = vec![accs.iter().map(FastNumAcc::finalize).collect()];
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
                        return Ok(Some(QueryResult {
                            columns: out_cols,
                            rows: out_rows,
                            rows_affected: 0,
                        }));
                    }
                }
            }
        }
    }

    if let Some(ref w) = sel.where_clause {
        if expr_has_subquery(w) || where_has_index_fastpath(w, &entry, eff_alias, params) {
            return Ok(None);
        }
    }
    if sel.having.as_ref().map_or(false, expr_has_subquery)
        || sel.group_by.iter().any(expr_has_subquery)
        || sel.order_by.iter().any(|ob| expr_has_subquery(&ob.expr))
    {
        return Ok(None);
    }
    for item in &sel.projection {
        match item {
            SelectItem::Expr { expr, .. } if !expr_has_subquery(expr) => {}
            _ => return Ok(None),
        }
    }

    let layout = RowLayout::from_schema(eff_alias, &entry.schema);
    let bound_filter = match &sel.where_clause {
        Some(w) => Some(bind_expr(w, &layout, params)?),
        None => None,
    };
    let fast_pred = bound_filter
        .as_ref()
        .and_then(|bf| FastRowPred::from_bound(bf, &entry, &db.json_dict));
    let pk_range = sel
        .where_clause
        .as_ref()
        .and_then(|w| super::try_extract_pk_range(w, &entry, eff_alias, params));
    let (pk_start, pk_end) = match &pk_range {
        Some((s, e, _)) => (
            s.as_ref().map(|k| k.as_slice()),
            e.as_ref().map(|k| k.as_slice()),
        ),
        None => (None, None),
    };

    // ---- Ultra-fast zero-allocation path: ungrouped numeric aggregates directly on RowView! ----
    if sel.group_by.is_empty()
        && sel.having.is_none()
        && sel.order_by.is_empty()
        && (bound_filter.is_none() || fast_pred.is_some())
    {
        let mut out_cols = Vec::with_capacity(sel.projection.len());
        let mut specs = Vec::with_capacity(sel.projection.len());
        let mut all_fast_num = true;
        for item in &sel.projection {
            let SelectItem::Expr { expr, alias } = item else {
                all_fast_num = false;
                break;
            };
            let Expr::Function {
                name: fname,
                args,
                distinct: false,
                filter: None,
                over: None,
            } = expr
            else {
                all_fast_num = false;
                break;
            };
            let Some(kind) = agg_kind_of(fname) else {
                all_fast_num = false;
                break;
            };
            let spec = if kind == AggKind::Count
                && args.len() == 1
                && matches!(&args[0], Expr::Column { table: None, name } if name == "*")
            {
                Some(FastNumAggSpec::CountStar)
            } else if args.len() == 1 {
                if let Expr::Column { table, name: cn } = &args[0] {
                    if let Ok(ci) = layout.resolve(table.as_deref(), cn) {
                        let dt = entry.schema.columns[ci].data_type;
                        match (kind, dt) {
                            (AggKind::Count, _) => Some(FastNumAggSpec::CountCol(ci)),
                            (AggKind::Sum, DataType::Int64) => Some(FastNumAggSpec::SumI64(ci)),
                            (AggKind::Sum, DataType::Float64) => Some(FastNumAggSpec::SumF64(ci)),
                            (AggKind::Avg, DataType::Int64) => Some(FastNumAggSpec::AvgI64(ci)),
                            (AggKind::Avg, DataType::Float64) => Some(FastNumAggSpec::AvgF64(ci)),
                            (AggKind::Min, DataType::Int64) => Some(FastNumAggSpec::MinI64(ci)),
                            (AggKind::Max, DataType::Int64) => Some(FastNumAggSpec::MaxI64(ci)),
                            (AggKind::Min, DataType::Float64) => Some(FastNumAggSpec::MinF64(ci)),
                            (AggKind::Max, DataType::Float64) => Some(FastNumAggSpec::MaxF64(ci)),
                            _ => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let Some(s) = spec else {
                all_fast_num = false;
                break;
            };
            out_cols.push(alias.clone().unwrap_or_else(|| expr_default_name(expr)));
            specs.push(s);
        }

        if all_fast_num && !specs.is_empty() {
            let mut accs: Vec<FastNumAcc> = specs.iter().map(|&s| FastNumAcc::from_spec(s)).collect();
            let schema = &entry.schema;
            let mut fallback_keys: Vec<Vec<u8>> = Vec::new();
            {
                let vis = db.txn_mgr.visibility_guard();
                let mut cancel_tick = 0u32;
                let mut canceled = false;
                entry.tree.scan_range(pk_start, pk_end, |k, bytes| {
                    cancel_tick = cancel_tick.wrapping_add(1);
                    if (cancel_tick & 1023) == 0 && dovetail_common::check_query_canceled().is_err() {
                        canceled = true;
                        return false;
                    }
                    if let Ok(view) = RowView::new(bytes, schema) {
                        if vis.is_visible(view.xmin(), view.xmax(), snap) {
                            if fast_pred.as_ref().map_or(true, |fp| fp.eval_view(&view)) {
                                for (acc, &spec) in accs.iter_mut().zip(specs.iter()) {
                                    acc.update_view(spec, &view);
                                }
                            }
                        } else if vis.may_have_older_version(view.xmin(), snap) {
                            fallback_keys.push(k.to_vec());
                        }
                    }
                    true
                })?;
                if canceled {
                    return Err(dovetail_common::DovetailError::QueryCanceled);
                }
            }
            for k in fallback_keys {
                if let Some(old_bytes) =
                    db.find_older_version(&entry, &k, snap)?
                {
                    if let Ok(view) = RowView::new(&old_bytes, schema) {
                        if fast_pred.as_ref().map_or(true, |fp| fp.eval_view(&view)) {
                            for (acc, &spec) in accs.iter_mut().zip(specs.iter()) {
                                acc.update_view(spec, &view);
                            }
                        }
                    }
                }
            }

            let mut out_rows = vec![accs.iter().map(FastNumAcc::finalize).collect()];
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
            return Ok(Some(QueryResult {
                columns: out_cols,
                rows: out_rows,
                rows_affected: 0,
            }));
        }
    }

    // ---- Zero-allocation fast path 2: single-column GROUP BY (Text or Int64) + numeric aggregates! ----
    if sel.group_by.len() == 1
        && sel.having.is_none()
        && (bound_filter.is_none() || fast_pred.is_some())
    {
        if let Expr::Column {
            table: gtbl,
            name: gname,
        } = &sel.group_by[0]
        {
            if let Ok(gcol) = layout.resolve(gtbl.as_deref(), gname) {
                let gdt = entry.schema.columns[gcol].data_type;
                if matches!(gdt, DataType::Text | DataType::Int64) {
                    enum FastGbProj {
                        GroupCol,
                        Agg(usize),
                    }
                    let mut out_cols = Vec::with_capacity(sel.projection.len());
                    let mut proj_items = Vec::with_capacity(sel.projection.len());
                    let mut specs = Vec::new();
                    let mut all_ok = true;
                    for item in &sel.projection {
                        let SelectItem::Expr { expr, alias } = item else {
                            all_ok = false;
                            break;
                        };
                        let cname = alias.clone().unwrap_or_else(|| expr_default_name(expr));
                        if expr == &sel.group_by[0] {
                            out_cols.push(cname);
                            proj_items.push(FastGbProj::GroupCol);
                            continue;
                        }
                        let Expr::Function {
                            name: fname,
                            args,
                            distinct: false,
                            filter: None,
                            over: None,
                        } = expr
                        else {
                            all_ok = false;
                            break;
                        };
                        let Some(kind) = agg_kind_of(fname) else {
                            all_ok = false;
                            break;
                        };
                        let spec = if kind == AggKind::Count
                            && args.len() == 1
                            && matches!(&args[0], Expr::Column { table: None, name } if name == "*")
                        {
                            Some(FastNumAggSpec::CountStar)
                        } else if args.len() == 1 {
                            if let Expr::Column { table, name: cn } = &args[0] {
                                if let Ok(ci) = layout.resolve(table.as_deref(), cn) {
                                    let dt = entry.schema.columns[ci].data_type;
                                    match (kind, dt) {
                                        (AggKind::Count, _) => Some(FastNumAggSpec::CountCol(ci)),
                                        (AggKind::Sum, DataType::Int64) => {
                                            Some(FastNumAggSpec::SumI64(ci))
                                        }
                                        (AggKind::Sum, DataType::Float64) => {
                                            Some(FastNumAggSpec::SumF64(ci))
                                        }
                                        (AggKind::Avg, DataType::Int64) => {
                                            Some(FastNumAggSpec::AvgI64(ci))
                                        }
                                        (AggKind::Avg, DataType::Float64) => {
                                            Some(FastNumAggSpec::AvgF64(ci))
                                        }
                                        (AggKind::Min, DataType::Int64) => {
                                            Some(FastNumAggSpec::MinI64(ci))
                                        }
                                        (AggKind::Max, DataType::Int64) => {
                                            Some(FastNumAggSpec::MaxI64(ci))
                                        }
                                        (AggKind::Min, DataType::Float64) => {
                                            Some(FastNumAggSpec::MinF64(ci))
                                        }
                                        (AggKind::Max, DataType::Float64) => {
                                            Some(FastNumAggSpec::MaxF64(ci))
                                        }
                                        _ => None,
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let Some(s) = spec else {
                            all_ok = false;
                            break;
                        };
                        let idx = specs.len();
                        specs.push(s);
                        out_cols.push(cname);
                        proj_items.push(FastGbProj::Agg(idx));
                    }

                    // Resolve ORDER BY against projected columns
                    let mut sort_specs: Vec<(usize, bool, Option<bool>)> =
                        Vec::with_capacity(sel.order_by.len());
                    if all_ok {
                        for ob in &sel.order_by {
                            let idx_opt = match &ob.expr {
                                Expr::Column { name: cn, .. } => {
                                    out_cols.iter().position(|c| c.eq_ignore_ascii_case(cn))
                                }
                                Expr::Literal(Literal::Int(pos)) if *pos >= 1 => {
                                    Some((*pos as usize) - 1)
                                }
                                other => {
                                    let dname = expr_default_name(other);
                                    out_cols.iter().position(|c| c.eq_ignore_ascii_case(&dname))
                                }
                            };
                            if let Some(ci) = idx_opt {
                                if ci < out_cols.len() {
                                    sort_specs.push((ci, ob.desc, ob.nulls_first));
                                    continue;
                                }
                            }
                            all_ok = false;
                            break;
                        }
                    }

                    if all_ok {
                        let schema = &entry.schema;
                        let mut fallback_keys: Vec<Vec<u8>> = Vec::new();
                        let mut out_rows: Vec<Vec<Value>> = Vec::new();

                        if gdt == DataType::Text {
                            let mut text_groups: FxHashMap<String, Vec<FastNumAcc>> =
                                FxHashMap::default();
                            let mut null_group: Option<Vec<FastNumAcc>> = None;
                            let update_text_view = |view: &RowView<'_>,
                                                    text_groups: &mut FxHashMap<
                                String,
                                Vec<FastNumAcc>,
                            >,
                                                    null_group: &mut Option<Vec<FastNumAcc>>| {
                                if !fast_pred.as_ref().map_or(true, |fp| fp.eval_view(view)) {
                                    return;
                                }
                                let accs: &mut Vec<FastNumAcc> = match view.get_str(gcol) {
                                    Some(s) => {
                                        if let Some(existing) = text_groups.get_mut(s) {
                                            existing
                                        } else {
                                            text_groups.entry(s.to_owned()).or_insert_with(|| {
                                                specs
                                                    .iter()
                                                    .map(|&sp| FastNumAcc::from_spec(sp))
                                                    .collect()
                                            })
                                        }
                                    }
                                    None => null_group.get_or_insert_with(|| {
                                        specs
                                            .iter()
                                            .map(|&sp| FastNumAcc::from_spec(sp))
                                            .collect()
                                    }),
                                };
                                for (acc, &sp) in accs.iter_mut().zip(specs.iter()) {
                                    acc.update_view(sp, view);
                                }
                            };
                            {
                                let vis = db.txn_mgr.visibility_guard();
                                let work_mem = db.work_mem_bytes.load(std::sync::atomic::Ordering::Acquire);
                                let mut cancel_tick = 0u32;
                                let mut scan_err: Option<dovetail_common::DovetailError> = None;
                                entry.tree.scan_range(pk_start, pk_end, |k, bytes| {
                                    cancel_tick = cancel_tick.wrapping_add(1);
                                    if (cancel_tick & 1023) == 0 {
                                        if dovetail_common::check_query_canceled().is_err() {
                                            scan_err = Some(dovetail_common::DovetailError::QueryCanceled);
                                            return false;
                                        }
                                        if work_mem > 0 {
                                            let est = text_groups.capacity() * (200 + specs.len() * 48)
                                                + text_groups.len() * 64;
                                            if est > work_mem {
                                                scan_err = Some(dovetail_common::DovetailError::InvalidArgument(format!(
                                                    "GROUP BY work_mem exceeded ({} > {} bytes); hash spill-to-disk not supported",
                                                    est, work_mem
                                                )));
                                                return false;
                                            }
                                        }
                                    }
                                    if let Ok(view) = RowView::new(bytes, schema) {
                                        if vis.is_visible(view.xmin(), view.xmax(), snap) {
                                            update_text_view(&view, &mut text_groups, &mut null_group);
                                        } else if vis.may_have_older_version(view.xmin(), snap) {
                                            fallback_keys.push(k.to_vec());
                                        }
                                    }
                                    true
                                })?;
                                if let Some(e) = scan_err {
                                    return Err(e);
                                }
                            }
                            for k in fallback_keys {
                                if let Some(old_bytes) = db.find_older_version(&entry, &k, snap)?
                                {
                                    if let Ok(view) = RowView::new(&old_bytes, schema) {
                                        update_text_view(&view, &mut text_groups, &mut null_group);
                                    }
                                }
                            }
                            if let Some(accs) = null_group {
                                let mut r = Vec::with_capacity(proj_items.len());
                                for pi in &proj_items {
                                    match *pi {
                                        FastGbProj::GroupCol => r.push(Value::Null),
                                        FastGbProj::Agg(ai) => r.push(accs[ai].finalize()),
                                    }
                                }
                                out_rows.push(r);
                            }
                            for (kstr, accs) in text_groups {
                                let mut r = Vec::with_capacity(proj_items.len());
                                for pi in &proj_items {
                                    match *pi {
                                        FastGbProj::GroupCol => r.push(Value::Text(kstr.clone())),
                                        FastGbProj::Agg(ai) => r.push(accs[ai].finalize()),
                                    }
                                }
                                out_rows.push(r);
                            }
                        } else {
                            // Int64 group key
                            let mut int_groups: FxHashMap<Option<i64>, Vec<FastNumAcc>> =
                                FxHashMap::default();
                            let update_int_view = |view: &RowView<'_>,
                                                   int_groups: &mut FxHashMap<
                                Option<i64>,
                                Vec<FastNumAcc>,
                            >| {
                                if !fast_pred.as_ref().map_or(true, |fp| fp.eval_view(view)) {
                                    return;
                                }
                                let key = view.get_i64(gcol);
                                let accs = int_groups.entry(key).or_insert_with(|| {
                                    specs
                                        .iter()
                                        .map(|&sp| FastNumAcc::from_spec(sp))
                                        .collect()
                                });
                                for (acc, &sp) in accs.iter_mut().zip(specs.iter()) {
                                    acc.update_view(sp, view);
                                }
                            };
                            {
                                let vis = db.txn_mgr.visibility_guard();
                                let work_mem = db.work_mem_bytes.load(std::sync::atomic::Ordering::Acquire);
                                let mut cancel_tick = 0u32;
                                let mut scan_err: Option<dovetail_common::DovetailError> = None;
                                entry.tree.scan_range(pk_start, pk_end, |k, bytes| {
                                    cancel_tick = cancel_tick.wrapping_add(1);
                                    if (cancel_tick & 1023) == 0 {
                                        if dovetail_common::check_query_canceled().is_err() {
                                            scan_err = Some(dovetail_common::DovetailError::QueryCanceled);
                                            return false;
                                        }
                                        if work_mem > 0 {
                                            let est = int_groups.capacity() * (160 + specs.len() * 48);
                                            if est > work_mem {
                                                scan_err = Some(dovetail_common::DovetailError::InvalidArgument(format!(
                                                    "GROUP BY work_mem exceeded ({} > {} bytes); hash spill-to-disk not supported",
                                                    est, work_mem
                                                )));
                                                return false;
                                            }
                                        }
                                    }
                                    if let Ok(view) = RowView::new(bytes, schema) {
                                        if vis.is_visible(view.xmin(), view.xmax(), snap) {
                                            update_int_view(&view, &mut int_groups);
                                        } else if vis.may_have_older_version(view.xmin(), snap) {
                                            fallback_keys.push(k.to_vec());
                                        }
                                    }
                                    true
                                })?;
                                if let Some(e) = scan_err {
                                    return Err(e);
                                }
                            }
                            for k in fallback_keys {
                                if let Some(old_bytes) = db.find_older_version(&entry, &k, snap)?
                                {
                                    if let Ok(view) = RowView::new(&old_bytes, schema) {
                                        update_int_view(&view, &mut int_groups);
                                    }
                                }
                            }
                            for (kopt, accs) in int_groups {
                                let mut r = Vec::with_capacity(proj_items.len());
                                for pi in &proj_items {
                                    match *pi {
                                        FastGbProj::GroupCol => {
                                            r.push(kopt.map(Value::Int64).unwrap_or(Value::Null))
                                        }
                                        FastGbProj::Agg(ai) => r.push(accs[ai].finalize()),
                                    }
                                }
                                out_rows.push(r);
                            }
                        }

                        if !sort_specs.is_empty() {
                            out_rows.sort_by(|a, b| {
                                for &(col_idx, desc, nulls_first) in &sort_specs {
                                    let ord = compare_order_by_values(
                                        &a[col_idx],
                                        &b[col_idx],
                                        desc,
                                        nulls_first,
                                    );
                                    if ord != Ordering::Equal {
                                        return ord;
                                    }
                                }
                                Ordering::Equal
                            });
                        }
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
                        return Ok(Some(QueryResult {
                            columns: out_cols,
                            rows: out_rows,
                            rows_affected: 0,
                        }));
                    }
                }
            }
        }
    }

    // ---- General streaming single-table GROUP BY / aggregate path (O(#groups) RAM!) ----
    let mut group_exprs = Vec::with_capacity(sel.group_by.len());
    for g in &sel.group_by {
        group_exprs.push(bind_expr(g, &layout, params)?);
    }

    struct StreamAggSpec {
        kind: AggKind,
        distinct: bool,
        arg: Option<BoundExpr>,
        sep_arg: Option<BoundExpr>,
        filter: Option<BoundExpr>,
    }

    enum ProjItem {
        GroupCol(usize),
        AggIdx(usize),
    }

    // Only use streaming general path when every projection item is either a GROUP BY expr or a direct aggregate call
    // and HAVING/ORDER BY reference only projected columns / group cols (otherwise let general executor handle exotic expressions).
    if sel.having.is_some() {
        return Ok(None);
    }

    let mut out_cols = Vec::with_capacity(sel.projection.len());
    let mut proj_items = Vec::with_capacity(sel.projection.len());
    let mut agg_specs: Vec<StreamAggSpec> = Vec::new();

    for item in &sel.projection {
        let SelectItem::Expr { expr, alias } = item else {
            return Ok(None);
        };
        let cname = alias.clone().unwrap_or_else(|| expr_default_name(expr));
        if let Some(gpos) = sel.group_by.iter().position(|g| g == expr) {
            out_cols.push(cname);
            proj_items.push(ProjItem::GroupCol(gpos));
        } else if let Expr::Function {
            name: fname,
            args,
            distinct,
            filter,
            over: None,
        } = expr
        {
            let Some(kind) = agg_kind_of(fname) else {
                return Ok(None);
            };
            let arg = if args.is_empty()
                || matches!(&args[0], Expr::Column { table: None, name } if name == "*")
            {
                None
            } else {
                Some(bind_expr(&args[0], &layout, params)?)
            };
            let sep_arg = if kind == AggKind::StringAgg && args.len() >= 2 {
                Some(bind_expr(&args[1], &layout, params)?)
            } else {
                None
            };
            let bound_agg_filter = match filter {
                Some(f) => Some(bind_expr(f, &layout, params)?),
                None => None,
            };
            let idx = agg_specs.len();
            agg_specs.push(StreamAggSpec {
                kind,
                distinct: *distinct,
                arg,
                sep_arg,
                filter: bound_agg_filter,
            });
            out_cols.push(cname);
            proj_items.push(ProjItem::AggIdx(idx));
        } else {
            return Ok(None);
        }
    }

    // Resolve ORDER BY against projected columns (or ordinal positions).
    let mut sort_specs: Vec<(usize, bool, Option<bool>)> = Vec::with_capacity(sel.order_by.len());
    for ob in &sel.order_by {
        let idx_opt = match &ob.expr {
            Expr::Column { name: cn, .. } => {
                out_cols.iter().position(|c| c.eq_ignore_ascii_case(cn))
            }
            Expr::Literal(Literal::Int(pos)) if *pos >= 1 => Some((*pos as usize) - 1),
            other => {
                let dname = expr_default_name(other);
                out_cols.iter().position(|c| c.eq_ignore_ascii_case(&dname))
            }
        };
        let Some(ci) = idx_opt else {
            return Ok(None);
        };
        if ci >= out_cols.len() {
            return Ok(None);
        }
        sort_specs.push((ci, ob.desc, ob.nulls_first));
    }

    let make_accs = || -> Vec<AggAcc> {
        agg_specs
            .iter()
            .map(|s| AggAcc::new(s.kind, s.distinct))
            .collect()
    };

    let mut groups: FxHashMap<Vec<HashKey>, (Vec<Value>, Vec<AggAcc>)> = FxHashMap::default();
    let mut group_order: Vec<Vec<HashKey>> = Vec::new();
    let mut ungrouped_accs: Option<Vec<AggAcc>> = if sel.group_by.is_empty() {
        Some(make_accs())
    } else {
        None
    };

    let process_row = |row: &[Value],
                       groups: &mut FxHashMap<Vec<HashKey>, (Vec<Value>, Vec<AggAcc>)>,
                       group_order: &mut Vec<Vec<HashKey>>,
                       ungrouped_accs: &mut Option<Vec<AggAcc>>|
     -> Result<()> {
        if let Some(ref bf) = bound_filter {
            if !is_truthy(&eval_bound(bf, row, &db.json_dict)?) {
                return Ok(());
            }
        }
        let accs: &mut Vec<AggAcc> = if let Some(ref mut ua) = ungrouped_accs {
            ua
        } else {
            let mut gvals = Vec::with_capacity(group_exprs.len());
            let mut gkeys = Vec::with_capacity(group_exprs.len());
            for ge in &group_exprs {
                let v = eval_bound(ge, row, &db.json_dict)?;
                gkeys.push(HashKey::from_value(&v));
                gvals.push(v);
            }
            if !groups.contains_key(&gkeys) {
                group_order.push(gkeys.clone());
                groups.insert(gkeys.clone(), (gvals, make_accs()));
            }
            &mut groups.get_mut(&gkeys).unwrap().1
        };

        for (acc, spec) in accs.iter_mut().zip(agg_specs.iter()) {
            if let Some(ref f) = spec.filter {
                if !is_truthy(&eval_bound(f, row, &db.json_dict)?) {
                    continue;
                }
            }
            if let Some(ref sep_e) = spec.sep_arg {
                if let Value::Text(s) = eval_bound(sep_e, row, &db.json_dict)? {
                    acc.set_separator(s);
                }
            }
            match &spec.arg {
                None => acc.update(&Value::Int64(1)),
                Some(arg_e) => {
                    let v = eval_bound(arg_e, row, &db.json_dict)?;
                    acc.update(&v);
                }
            }
        }
        Ok(())
    };

    let schema = &entry.schema;
    let mut fallback_keys: Vec<Vec<u8>> = Vec::new();
    let mut scan_err: Option<dovetail_common::DovetailError> = None;

    {
        let vis = db.txn_mgr.visibility_guard();
        let work_mem = db.work_mem_bytes.load(std::sync::atomic::Ordering::Acquire);
        let mut cancel_tick = 0u32;
        entry.tree.scan_range(pk_start, pk_end, |k, bytes| {
            cancel_tick = cancel_tick.wrapping_add(1);
            if (cancel_tick & 1023) == 0 {
                if dovetail_common::check_query_canceled().is_err() {
                    scan_err = Some(dovetail_common::DovetailError::QueryCanceled);
                    return false;
                }
                if work_mem > 0 {
                    let est = groups.capacity() * 192 + group_order.capacity() * 64;
                    if est > work_mem {
                        scan_err = Some(dovetail_common::DovetailError::InvalidArgument(format!(
                            "GROUP BY work_mem exceeded ({} > {} bytes); hash spill-to-disk not supported",
                            est, work_mem
                        )));
                        return false;
                    }
                }
            }
            if let Ok(view) = RowView::new(bytes, schema) {
                if vis.is_visible(view.xmin(), view.xmax(), snap) {
                    if let Some(ref fp) = fast_pred {
                        if !fp.eval_view(&view) {
                            return true;
                        }
                    }
                    let row = view.decode_all();
                    if let Err(e) = process_row(&row, &mut groups, &mut group_order, &mut ungrouped_accs) {
                        scan_err = Some(e);
                        return false;
                    }
                } else if vis.may_have_older_version(view.xmin(), snap) {
                    fallback_keys.push(k.to_vec());
                }
            }
            true
        })?;
    }
    if let Some(e) = scan_err {
        return Err(e);
    }

    for k in fallback_keys {
        if let Some(old_bytes) = db.find_older_version(&entry, &k, snap)? {
            if let Ok(view) = RowView::new(&old_bytes, schema) {
                if let Some(ref fp) = fast_pred {
                    if !fp.eval_view(&view) {
                        continue;
                    }
                }
                let row = view.decode_all();
                process_row(&row, &mut groups, &mut group_order, &mut ungrouped_accs)?;
            }
        }
    }

    let mut out_rows: Vec<Vec<Value>> = if let Some(ua) = ungrouped_accs {
        let mut r = Vec::with_capacity(proj_items.len());
        for pi in &proj_items {
            match *pi {
                ProjItem::AggIdx(ai) => r.push(ua[ai].finalize_with_dict(&db.json_dict)),
                ProjItem::GroupCol(_) => r.push(Value::Null),
            }
        }
        vec![r]
    } else {
        let mut rows = Vec::with_capacity(group_order.len());
        for gk in group_order {
            if let Some((gvals, accs)) = groups.remove(&gk) {
                let mut r = Vec::with_capacity(proj_items.len());
                for pi in &proj_items {
                    match *pi {
                        ProjItem::GroupCol(gi) => r.push(gvals[gi].clone()),
                        ProjItem::AggIdx(ai) => r.push(accs[ai].finalize_with_dict(&db.json_dict)),
                    }
                }
                rows.push(r);
            }
        }
        rows
    };

    if !sort_specs.is_empty() {
        out_rows.sort_by(|a, b| {
            for &(col_idx, desc, nulls_first) in &sort_specs {
                let ord = compare_order_by_values(&a[col_idx], &b[col_idx], desc, nulls_first);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
    }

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

    Ok(Some(QueryResult {
        columns: out_cols,
        rows: out_rows,
        rows_affected: 0,
    }))
}

// ============================================================================
// Public Database / Connection Streaming Entry Points
// ============================================================================

impl Database {
    /// Opens a pull-based `SqlRowCursor` (streaming 1 leaf page at a time when eligible,
    /// falling back transparently to `QueryResult` for complex queries/DML/DDL).
    pub fn open_cursor_arc(
        db: Arc<Self>,
        sql: &str,
        params: &[Value],
    ) -> Result<SqlRowCursor> {
        let prepared = db.prepare(sql)?;
        Self::open_prepared_cursor_arc(db, &prepared, params)
    }

    /// Opens a pull-based `SqlRowCursor` for a `PreparedStatement` (autocommit snapshot).
    pub fn open_prepared_cursor_arc(
        db: Arc<Self>,
        prepared: &PreparedStatement,
        params: &[Value],
    ) -> Result<SqlRowCursor> {
        if prepared.extra_stmts.is_empty() && prepared.fast_pk_select.is_none() {
            if let Statement::Select(ref sel) = prepared.stmt {
                // The registered reader keeps VACUUM from replacing the file while the cursor is open.
                let (snap, stream) = {
                    let _op = db.ops.enter();
                    let snap = db.txn_mgr.begin();
                    let stream = BTreeStreamState::try_prepare(&db, sel, params, &snap);
                    (snap, stream)
                };
                match stream {
                    Ok(Some((cols, state))) => {
                        return Ok(SqlRowCursor::from_stream(
                            db,
                            cols,
                            state,
                            Some(snap.txn_id),
                        ));
                    }
                    Ok(None) => {
                        db.txn_mgr.end_read_only(snap.txn_id);
                    }
                    Err(e) => {
                        db.txn_mgr.end_read_only(snap.txn_id);
                        return Err(e);
                    }
                }
            }
        }
        let res = db.execute_prepared(prepared, params)?;
        Ok(SqlRowCursor::from_result(res))
    }

    /// Streams rows from any SQL query directly into `on_row` in bounded O(1) memory (~20 KiB + buffer pool)
    /// without materializing `Vec<Vec<Value>>`. Returning `false` from `on_row` stops scanning early!
    /// Returns `(column_names, rows_affected)`.
    pub fn execute_sql_stream<F>(
        &self,
        sql: &str,
        params: &[Value],
        on_row: F,
    ) -> Result<(Vec<String>, u64)>
    where
        F: FnMut(Vec<Value>) -> bool,
    {
        let prepared = self.prepare(sql)?;
        self.execute_prepared_stream(&prepared, params, on_row)
    }

    /// Streams rows from a `PreparedStatement` directly into `on_row` in bounded O(1) memory.
    pub fn execute_prepared_stream<F>(
        &self,
        prepared: &PreparedStatement,
        params: &[Value],
        mut on_row: F,
    ) -> Result<(Vec<String>, u64)>
    where
        F: FnMut(Vec<Value>) -> bool,
    {
        if prepared.extra_stmts.is_empty() && prepared.fast_pk_select.is_none() {
            if let Statement::Select(ref sel) = prepared.stmt {
                let _op = self.ops.enter();
                let snap = self.txn_mgr.read_snapshot();
                if let Some((cols, mut state)) =
                    BTreeStreamState::try_prepare(self, sel, params, &snap)?
                {
                    while let Some(row) = state.next_row(self)? {
                        if !on_row(row) {
                            break;
                        }
                    }
                    return Ok((cols, 0));
                }
            }
        }
        let res = self.execute_prepared(prepared, params)?;
        let cols = res.columns;
        let affected = res.rows_affected;
        for row in res.rows {
            if !on_row(row) {
                break;
            }
        }
        Ok((cols, affected))
    }

    /// Zero-copy streaming SQL query yielding borrowed `ValueRef<'_>` slices directly from 16 KiB
    /// B+Tree leaf pages (zero per-row heap allocations for `SELECT *` / `SELECT cols`, equivalent
    /// to SQLite's `sqlite3_step` + `sqlite3_column_*` borrowed views).
    pub fn execute_sql_stream_refs<F>(
        &self,
        sql: &str,
        params: &[Value],
        on_row: F,
    ) -> Result<(Vec<String>, u64)>
    where
        F: FnMut(&[ValueRef<'_>]) -> bool,
    {
        let prepared = self.prepare(sql)?;
        self.execute_prepared_stream_refs(&prepared, params, on_row)
    }

    /// Zero-copy streaming execution of a `PreparedStatement` yielding `&[ValueRef<'_>]`.
    pub fn execute_prepared_stream_refs<F>(
        &self,
        prepared: &PreparedStatement,
        params: &[Value],
        mut on_row: F,
    ) -> Result<(Vec<String>, u64)>
    where
        F: FnMut(&[ValueRef<'_>]) -> bool,
    {
        if prepared.extra_stmts.is_empty() && prepared.fast_pk_select.is_none() {
            if let Statement::Select(ref sel) = prepared.stmt {
                let _op = self.ops.enter();
                let snap = self.txn_mgr.read_snapshot();
                if let Some((cols, state)) =
                    BTreeStreamState::try_prepare(self, sel, params, &snap)?
                {
                    if let StreamProjection::DirectCols(ref proj_cols) = state.projection {
                        if state.bound_filter.is_none() || state.fast_pred.is_some() {
                            if state.exhausted || state.limit_remaining == Some(0) {
                                return Ok((cols, 0));
                            }
                            let schema = &state.entry.schema;
                            let fast_pred = state.fast_pred.as_ref();
                            let mut offset_rem = state.offset_remaining;
                            let mut limit_rem = state.limit_remaining;
                            let ncols = proj_cols.len();
                            let mut fallback_keys: Vec<Vec<u8>> = Vec::new();
                            let mut stopped = false;

                            let emit_view = |view: &RowView<'_>,
                                             offset_rem: &mut usize,
                                             limit_rem: &mut Option<usize>,
                                             on_row: &mut F|
                             -> bool {
                                if let Some(fp) = fast_pred {
                                    if !fp.eval_view(view) {
                                        return true;
                                    }
                                }
                                if *offset_rem > 0 {
                                    *offset_rem -= 1;
                                    return true;
                                }
                                if let Some(ref mut rem) = limit_rem {
                                    if *rem == 0 {
                                        return false;
                                    }
                                    *rem -= 1;
                                }
                                let keep = if ncols <= 16 {
                                    let mut stack_buf = [ValueRef::Null; 16];
                                    for (i, &ci) in proj_cols.iter().enumerate() {
                                        stack_buf[i] = view.get_value(ci);
                                    }
                                    on_row(&stack_buf[..ncols])
                                } else {
                                    let mut heap_buf = Vec::with_capacity(ncols);
                                    for &ci in proj_cols {
                                        heap_buf.push(view.get_value(ci));
                                    }
                                    on_row(&heap_buf)
                                };
                                if !keep {
                                    return false;
                                }
                                *limit_rem != Some(0)
                            };

                            {
                                let vis = self.txn_mgr.visibility_guard();
                                state.entry.tree.scan_range(
                                    state.pk_start.as_ref().map(|k| k.as_slice()),
                                    state.pk_end.as_ref().map(|k| k.as_slice()),
                                    |k, bytes| {
                                    if let Ok(view) = RowView::new(bytes, schema) {
                                        if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                                            if !emit_view(
                                                &view,
                                                &mut offset_rem,
                                                &mut limit_rem,
                                                &mut on_row,
                                            ) {
                                                stopped = true;
                                                return false;
                                            }
                                        } else if vis.may_have_older_version(view.xmin(), &snap) {
                                            fallback_keys.push(k.to_vec());
                                        }
                                    }
                                    true
                                })?;
                            }

                            if !stopped {
                                for k in fallback_keys {
                                    if let Some(old_bytes) = self.find_older_version(&state.entry, &k, &snap)? {
                                        if let Ok(view) = RowView::new(&old_bytes, schema) {
                                            if !emit_view(
                                                &view,
                                                &mut offset_rem,
                                                &mut limit_rem,
                                                &mut on_row,
                                            ) {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            return Ok((cols, 0));
                        }
                    }
                }
            }
        }

        // General fallback: stream owned rows and borrow ValueRef per row
        self.execute_prepared_stream(prepared, params, |row| {
            let refs: Vec<ValueRef<'_>> = row.iter().map(value_as_ref).collect();
            on_row(&refs)
        })
    }
}

#[inline]
fn value_as_ref(v: &Value) -> ValueRef<'_> {
    match v {
        Value::Null => ValueRef::Null,
        Value::Bool(b) => ValueRef::Bool(*b),
        Value::Int64(n) => ValueRef::Int64(*n),
        Value::Float64(f) => ValueRef::Float64(*f),
        Value::Timestamp(t) => ValueRef::Timestamp(*t),
        Value::TimestampTz(t) => ValueRef::TimestampTz(*t),
        Value::Text(s) => ValueRef::Text(s.as_str()),
        Value::Blob(b) => ValueRef::Blob(b.as_slice()),
        Value::Jsonb(b) => ValueRef::Jsonb(b.as_slice()),
        Value::Decimal(d) => ValueRef::Decimal(*d),
        Value::Date(d) => ValueRef::Date(*d),
        Value::Time(t) => ValueRef::Time(*t),
        Value::Uuid(u) => ValueRef::Uuid(*u),
        Value::Array(b) => ValueRef::Array(b.as_slice()),
    }
}
