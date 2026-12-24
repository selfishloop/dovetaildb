use std::cmp::Ordering;
use std::collections::HashMap;

use dovetail_common::{DataType, DovetailError, Result, TableId, Value};
use dovetail_sql::{BinaryOp, Expr, JoinType, Literal, SelectItem, SelectStmt, UnaryOp};
use dovetail_storage::RowView;
use dovetail_txn::Snapshot;

use crate::exec::expr::{
    bind_expr, compare_order_by_values, eval_bound, is_truthy, BoundExpr, RowLayout,
};
use crate::exec::hash_join::{flatten_and, FxHashMap, JoinBloomFilter};
use crate::exec::{
    agg_kind_of, expr_default_name, has_aggregates, partition_pushdown_predicates, AggAcc, AggKind,
    QueryResult,
};
use crate::{Database, TableEntry};

/// Zero-allocation Pipelined Streaming Star-Join + Hash-Aggregate Engine (HyPer/DuckDB style).
///
/// Triggers automatically when a SELECT query has:
/// - `FROM fact INNER JOIN dim_1 ON fact.fk_1 = dim_1.pk_1 [INNER JOIN dim_2 ...]`
/// - Integer equi-join keys where each dimension key is unique (PK or unique build key)
/// - `GROUP BY` / aggregates (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`) with no `DISTINCT`
/// - Simple pushable predicates on fact and/or dimension tables (no GIN-indexed fact where INLJ wins)
///
/// Streams the fact table directly from 16KB B+Tree leaf pages (`RowView`) without materializing
/// intermediate `Vec<Value>` tuples, probing L1/L2 Bloom Filters + `FxHashMap<i64, u32>` and
/// updating a packed `u128` group-key `FxHashMap` with ZERO per-row heap allocations!
pub fn try_exec_pipelined_star_join_agg(
    db: &Database,
    sel: &SelectStmt,
    params: &[Value],
    snap: &Snapshot,
) -> Result<Option<QueryResult>> {
    if sel.joins.is_empty()
        || sel.distinct
        || !sel.distinct_on.is_empty()
        || sel.grouping_sets.is_some()
        || sel.having.is_some()
        || !sel.ctes.is_empty()
        || sel.set_op.is_some()
        || crate::exec::window::has_window_functions(&sel.projection)
    {
        return Ok(None);
    }
    if sel.group_by.is_empty() && !has_aggregates(&sel.projection) {
        return Ok(None);
    }
    if !sel
        .joins
        .iter()
        .all(|j| j.join_type == JoinType::Inner && !j.natural && j.using_cols.is_empty())
    {
        return Ok(None);
    }
    if let Some(ref w) = sel.where_clause {
        if expr_has_subquery(w) {
            return Ok(None);
        }
    }

    let Some(from_ref) = &sel.from else {
        return Ok(None);
    };
    let Some(from_tbl_name) = from_ref.table_name() else {
        return Ok(None);
    };
    let Some(fact_tid) = db.table_id(from_tbl_name) else {
        return Ok(None);
    };
    let fact_entry = db.get_table(fact_tid)?;
    let fact_alias = from_ref.effective_name();
    let fact_layout = RowLayout::from_schema(fact_alias, &fact_entry.schema);

    // Split WHERE conjuncts
    let mut where_conjuncts: Vec<Expr> = Vec::new();
    if let Some(w) = &sel.where_clause {
        let mut refs = Vec::new();
        flatten_and(w, &mut refs);
        where_conjuncts.extend(refs.into_iter().cloned());
    }

    let (fact_pushed, mut remaining_where) =
        partition_pushdown_predicates(where_conjuncts, &fact_layout, params);

    // If fact has a JSON GIN / Expression index match, let the index + INLJ path handle it!
    if let Some(ref fw) = fact_pushed {
        if !fact_entry.json_indexes.read().unwrap().is_empty() {
            if super::try_match_json_gin_index(fw, &fact_entry, fact_alias, params).is_some()
                || super::try_match_json_expr_index(fw, &fact_entry, fact_alias, params).is_some()
            {
                return Ok(None);
            }
        }
    }

    // Parse optional simple zero-copy i64 predicate on fact (e.g. `o.qty >= 3`)
    let fact_fast_pred = match &fact_pushed {
        None => None,
        Some(fw) => {
            let bound = bind_expr(fw, &fact_layout, params)?;
            match extract_fast_i64_pred(&bound, &fact_entry) {
                Some(p) => Some(p),
                None => return Ok(None), // complex fact filter -> use general engine
            }
        }
    };

    // Inspect each JOIN dimension: must be `fact.fk_col = dim.dim_key_col` (both Int64)
    struct DimSpec {
        tid: TableId,
        alias: String,
        fact_fk_col: usize,
        dim_key_col: usize,
        pushed_where: Option<Expr>,
        layout: RowLayout,
    }

    let mut dim_specs = Vec::with_capacity(sel.joins.len());
    for j in &sel.joins {
        let Some(on_expr) = &j.on else {
            return Ok(None);
        };
        let Some(dim_tbl_name) = j.right.table_name() else {
            return Ok(None);
        };
        let Some(d_tid) = db.table_id(dim_tbl_name) else {
            return Ok(None);
        };
        let d_entry = db.get_table(d_tid)?;
        let d_alias = j.right.effective_name().to_owned();
        let d_layout = RowLayout::from_schema(&d_alias, &d_entry.schema);

        let Some((fact_fk_col, dim_key_col)) =
            extract_simple_i64_equi_join(on_expr, &fact_layout, &fact_entry, &d_layout, &d_entry)
        else {
            return Ok(None);
        };

        let (d_pushed, rest) = partition_pushdown_predicates(remaining_where, &d_layout, params);
        remaining_where = rest;

        dim_specs.push(DimSpec {
            tid: d_tid,
            alias: d_alias,
            fact_fk_col,
            dim_key_col,
            pushed_where: d_pushed,
            layout: d_layout,
        });
    }

    // Any unpushed cross-table WHERE conjuncts -> fallback to general engine
    if !remaining_where.is_empty() {
        return Ok(None);
    }

    // Resolve GROUP BY columns (up to 2 group-by columns packed into u128 for zero-alloc hashing!)
    if sel.group_by.len() > 2 {
        return Ok(None);
    }

    #[derive(Clone, Copy)]
    enum ColSource {
        Fact(usize),
        Dim { dim_idx: usize, col_idx: usize },
    }

    #[derive(Clone)]
    enum PipeExpr {
        Col(ColSource),
        IntLit(i64),
        FloatLit(f64),
        Neg(Box<PipeExpr>),
        Binary {
            left: Box<PipeExpr>,
            op: BinaryOp,
            right: Box<PipeExpr>,
        },
    }

    let is_numeric_src = |src: ColSource| -> bool {
        let dt = match src {
            ColSource::Fact(ci) => fact_entry.schema.columns[ci].data_type,
            ColSource::Dim { dim_idx, col_idx } => {
                // Resolved later against dim schema; accept Int64/Float64/Timestamp
                let _ = (dim_idx, col_idx);
                return true;
            }
        };
        matches!(
            dt,
            DataType::Int64 | DataType::Float64 | DataType::Timestamp | DataType::TimestampTz
        )
    };

    let resolve_col = |expr: &Expr| -> Option<ColSource> {
        let Expr::Column { table, name } = expr else {
            return None;
        };
        if let Some(t) = table {
            if t.eq_ignore_ascii_case(fact_alias) {
                return fact_entry.schema.column_index(name).map(ColSource::Fact);
            }
            for (di, ds) in dim_specs.iter().enumerate() {
                if t.eq_ignore_ascii_case(&ds.alias) {
                    return ds
                        .layout
                        .resolve(Some(&ds.alias), name)
                        .ok()
                        .map(|col_idx| ColSource::Dim {
                            dim_idx: di,
                            col_idx,
                        });
                }
            }
            None
        } else {
            if let Some(ci) = fact_entry.schema.column_index(name) {
                return Some(ColSource::Fact(ci));
            }
            for (di, ds) in dim_specs.iter().enumerate() {
                if let Ok(ci) = ds.layout.resolve(None, name) {
                    return Some(ColSource::Dim {
                        dim_idx: di,
                        col_idx: ci,
                    });
                }
            }
            None
        }
    };

    fn compile_pipe_expr(
        expr: &Expr,
        params: &[Value],
        resolve_col: &dyn Fn(&Expr) -> Option<ColSource>,
        is_numeric_src: &dyn Fn(ColSource) -> bool,
    ) -> Option<PipeExpr> {
        match expr {
            Expr::Column { .. } => {
                let src = resolve_col(expr)?;
                if !is_numeric_src(src) {
                    return None;
                }
                Some(PipeExpr::Col(src))
            }
            Expr::Literal(Literal::Int(n)) => Some(PipeExpr::IntLit(*n)),
            Expr::Literal(Literal::Float(f)) => Some(PipeExpr::FloatLit(*f)),
            Expr::Param(idx) => match params.get(idx.saturating_sub(1))? {
                Value::Int64(n) => Some(PipeExpr::IntLit(*n)),
                Value::Float64(f) => Some(PipeExpr::FloatLit(*f)),
                _ => None,
            },
            Expr::UnaryOp {
                op: UnaryOp::Neg,
                expr: inner,
            } => Some(PipeExpr::Neg(Box::new(compile_pipe_expr(
                inner,
                params,
                resolve_col,
                is_numeric_src,
            )?))),
            Expr::BinaryOp { left, op, right }
                if matches!(
                    op,
                    BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div
                ) =>
            {
                let l = compile_pipe_expr(left, params, resolve_col, is_numeric_src)?;
                let r = compile_pipe_expr(right, params, resolve_col, is_numeric_src)?;
                Some(PipeExpr::Binary {
                    left: Box::new(l),
                    op: *op,
                    right: Box::new(r),
                })
            }
            _ => None,
        }
    }

    fn collect_pipe_dims(expr: &PipeExpr, needed: &mut [Vec<usize>]) {
        match expr {
            PipeExpr::Col(ColSource::Dim { dim_idx, col_idx }) => {
                if !needed[*dim_idx].contains(col_idx) {
                    needed[*dim_idx].push(*col_idx);
                }
            }
            PipeExpr::Col(ColSource::Fact(_)) | PipeExpr::IntLit(_) | PipeExpr::FloatLit(_) => {}
            PipeExpr::Neg(inner) => collect_pipe_dims(inner, needed),
            PipeExpr::Binary { left, right, .. } => {
                collect_pipe_dims(left, needed);
                collect_pipe_dims(right, needed);
            }
        }
    }

    let mut group_sources = Vec::with_capacity(sel.group_by.len());
    for g in &sel.group_by {
        let Some(src) = resolve_col(g) else {
            return Ok(None);
        };
        if let ColSource::Fact(ci) = src {
            if !matches!(
                fact_entry.schema.columns[ci].data_type,
                DataType::Text | DataType::Int64 | DataType::Timestamp | DataType::TimestampTz
            ) {
                return Ok(None);
            }
        }
        group_sources.push(src);
    }

    // Parse SELECT projection items: each must be either a GROUP BY column or a simple aggregate
    enum ProjItem {
        GroupCol(usize), // index into group_sources
        Agg,
    }

    let mut out_cols = Vec::with_capacity(sel.projection.len());
    let mut proj_items = Vec::with_capacity(sel.projection.len());
    let mut agg_specs: Vec<(AggKind, Option<PipeExpr>)> = Vec::new();

    for item in &sel.projection {
        let SelectItem::Expr { expr, alias } = item else {
            return Ok(None);
        };
        let col_name = alias.clone().unwrap_or_else(|| expr_default_name(expr));
        if let Some(gpos) = sel.group_by.iter().position(|g| g == expr) {
            out_cols.push(col_name);
            proj_items.push(ProjItem::GroupCol(gpos));
        } else if let Expr::Function {
            name,
            args,
            distinct,
            filter: None,
            over: None,
        } = expr
        {
            if *distinct {
                return Ok(None);
            }
            let Some(kind) = agg_kind_of(name) else {
                return Ok(None);
            };
            if matches!(kind, AggKind::StringAgg | AggKind::JsonbAgg) {
                return Ok(None);
            }
            let arg_expr = if args.len() == 1
                && !matches!(&args[0], Expr::Column { table: None, name } if name == "*")
            {
                let Some(pe) = compile_pipe_expr(&args[0], params, &resolve_col, &is_numeric_src)
                else {
                    return Ok(None);
                };
                Some(pe)
            } else {
                None
            };
            agg_specs.push((kind, arg_expr));
            out_cols.push(col_name);
            proj_items.push(ProjItem::Agg);
        } else {
            return Ok(None);
        }
    }

    // Build compact dictionary-encoded Dimension Hash Tables + Bloom Filters!
    // Each dimension stores ONLY its needed columns as compact arrays indexed by `dim_row_id`!
    struct BuiltDim {
        fact_fk_col: usize,
        bloom: JoinBloomFilter,
        /// Maps dim_key (i64) -> row_idx (u32). If duplicate keys exist, bails out cleanly to general join!
        map: FxHashMap<i64, u32>,
        /// For each column index of this dim used as a TEXT group key, stores compact `Option<u32>` string IDs!
        str_col_ids: HashMap<usize, (Vec<Option<u32>>, Vec<String>)>,
        /// For each Int64/Timestamp column index of this dim, stores `Option<i64>` per row!
        i64_cols: HashMap<usize, Vec<Option<i64>>>,
        /// For each Float64 column index of this dim, stores `Option<f64>` per row!
        f64_cols: HashMap<usize, Vec<Option<f64>>>,
    }

    let mut needed_dim_cols: Vec<Vec<usize>> = vec![Vec::new(); dim_specs.len()];
    for src in &group_sources {
        if let ColSource::Dim { dim_idx, col_idx } = *src {
            if !needed_dim_cols[dim_idx].contains(&col_idx) {
                needed_dim_cols[dim_idx].push(col_idx);
            }
        }
    }
    for (_, arg_expr) in &agg_specs {
        if let Some(pe) = arg_expr {
            collect_pipe_dims(pe, &mut needed_dim_cols);
        }
    }

    let mut built_dims = Vec::with_capacity(dim_specs.len());
    for (di, ds) in dim_specs.iter().enumerate() {
        let d_entry = db.get_table(ds.tid)?;
        let d_schema = &d_entry.schema;
        let bound_filter = match &ds.pushed_where {
            Some(w) => Some(bind_expr(w, &ds.layout, params)?),
            None => None,
        };
        // Fast check for simple `col_text = 'const'` on dimension table (e.g. `u.tier = 'platinum'`)!
        let fast_str_pred = bound_filter.as_ref().and_then(|bf| match bf {
            BoundExpr::Binary {
                left,
                op: BinaryOp::Eq,
                right,
            } => match (left.as_ref(), right.as_ref()) {
                (BoundExpr::Column(c), BoundExpr::Literal(Value::Text(s)))
                    if d_schema.columns[*c].data_type == DataType::Text =>
                {
                    Some((*c, s.as_str()))
                }
                _ => None,
            },
            _ => None,
        });

        let mut str_maps: HashMap<usize, (HashMap<String, u32>, Vec<String>, Vec<Option<u32>>)> =
            HashMap::new();
        let mut i64_cols: HashMap<usize, Vec<Option<i64>>> = HashMap::new();
        let mut f64_cols: HashMap<usize, Vec<Option<f64>>> = HashMap::new();
        for &c in &needed_dim_cols[di] {
            match d_schema.columns[c].data_type {
                DataType::Text => {
                    str_maps.insert(c, (HashMap::new(), Vec::new(), Vec::new()));
                }
                DataType::Int64 | DataType::Timestamp | DataType::TimestampTz => {
                    i64_cols.insert(c, Vec::new());
                }
                DataType::Float64 => {
                    // Float64 is allowed in aggregate expressions, not packed u64 group keys.
                    if group_sources.iter().any(|gs| {
                        matches!(gs, ColSource::Dim { dim_idx, col_idx } if *dim_idx == di && *col_idx == c)
                    }) {
                        return Ok(None);
                    }
                    f64_cols.insert(c, Vec::new());
                }
                _ => return Ok(None),
            }
        }

        let mut keys_collected: Vec<i64> = Vec::with_capacity(1024);
        let mut duplicate_key = false;
        // The snapshot may see an older version of a row: leave that to the general engine.
        let mut needs_older_version = false;
        let mut failed = None;
        let vis = db.txn_mgr.visibility_guard();
        let mut map: FxHashMap<i64, u32> =
            FxHashMap::with_capacity_and_hasher(1024, Default::default());

        d_entry.tree.scan_range(None, None, |_k, bytes| {
            if duplicate_key {
                return false;
            }
            if let Ok(view) = RowView::new(bytes, d_schema) {
                if !vis.is_visible(view.xmin(), view.xmax(), snap) {
                    needs_older_version = vis.may_have_older_version(view.xmin(), snap);
                    return !needs_older_version;
                }
                if let Some((fc, target)) = fast_str_pred {
                    if !view.eq_str(fc, target) {
                        return true;
                    }
                } else if let Some(ref bf) = bound_filter {
                    let row = view.decode_all();
                    match eval_bound(bf, &row, &db.json_dict) {
                        Ok(v) if is_truthy(&v) => {}
                        Ok(_) => return true,
                        Err(e) => {
                            failed = Some(e);
                            return false;
                        }
                    }
                }

                let Some(dk) = view.get_i64(ds.dim_key_col) else {
                    return true;
                };
                let row_id = keys_collected.len() as u32;
                if map.insert(dk, row_id).is_some() {
                    duplicate_key = true;
                    return false;
                }
                keys_collected.push(dk);

                for (&c, (s2id, id2s, col_vec)) in &mut str_maps {
                    if let Some(s) = view.get_str(c) {
                        let sid = if let Some(&id) = s2id.get(s) {
                            id
                        } else {
                            let id = id2s.len() as u32;
                            id2s.push(s.to_owned());
                            s2id.insert(s.to_owned(), id);
                            id
                        };
                        col_vec.push(Some(sid));
                    } else {
                        col_vec.push(None);
                    }
                }
                for (&c, col_vec) in &mut i64_cols {
                    col_vec.push(view.get_i64(c));
                }
                for (&c, col_vec) in &mut f64_cols {
                    col_vec.push(view.get_f64(c));
                }
            }
            true
        })?;
        drop(vis);

        if let Some(e) = failed {
            return Err(e);
        }
        if duplicate_key || needs_older_version {
            return Ok(None); // non-unique dim key -> use general Hash Join
        }

        let mut bloom = JoinBloomFilter::with_capacity(keys_collected.len());
        for &k in &keys_collected {
            bloom.insert_hash((k as u64).wrapping_mul(0x517C_C1B7_2722_0A95));
        }

        let str_col_ids = str_maps
            .into_iter()
            .map(|(c, (_, id2s, vec))| (c, (vec, id2s)))
            .collect();

        built_dims.push(BuiltDim {
            fact_fk_col: ds.fact_fk_col,
            bloom,
            map,
            str_col_ids,
            i64_cols,
            f64_cols,
        });
    }

    #[derive(Clone, Copy)]
    enum PipeVal {
        Int(i64),
        Float(f64),
    }

    #[inline]
    fn eval_pipe_expr(
        expr: &PipeExpr,
        fact_view: &RowView<'_>,
        fact_schema: &dovetail_common::TableSchema,
        dim_row_ids: &[u32; 8],
        built_dims: &[BuiltDim],
    ) -> Result<Option<PipeVal>> {
        match expr {
            PipeExpr::IntLit(n) => Ok(Some(PipeVal::Int(*n))),
            PipeExpr::FloatLit(f) => Ok(Some(PipeVal::Float(*f))),
            PipeExpr::Col(ColSource::Fact(ci)) => match fact_schema.columns[*ci].data_type {
                DataType::Float64 => Ok(fact_view.get_f64(*ci).map(PipeVal::Float)),
                _ => Ok(fact_view.get_i64(*ci).map(PipeVal::Int)),
            },
            PipeExpr::Col(ColSource::Dim { dim_idx, col_idx }) => {
                let rid = dim_row_ids[*dim_idx] as usize;
                let dim = &built_dims[*dim_idx];
                if let Some(vec) = dim.i64_cols.get(col_idx) {
                    Ok(vec[rid].map(PipeVal::Int))
                } else if let Some(vec) = dim.f64_cols.get(col_idx) {
                    Ok(vec[rid].map(PipeVal::Float))
                } else {
                    Ok(None)
                }
            }
            PipeExpr::Neg(inner) => {
                let Some(v) =
                    eval_pipe_expr(inner, fact_view, fact_schema, dim_row_ids, built_dims)?
                else {
                    return Ok(None);
                };
                Ok(Some(match v {
                    PipeVal::Int(n) => PipeVal::Int(n.wrapping_neg()),
                    PipeVal::Float(f) => PipeVal::Float(-f),
                }))
            }
            PipeExpr::Binary { left, op, right } => {
                let Some(lv) =
                    eval_pipe_expr(left, fact_view, fact_schema, dim_row_ids, built_dims)?
                else {
                    return Ok(None);
                };
                let Some(rv) =
                    eval_pipe_expr(right, fact_view, fact_schema, dim_row_ids, built_dims)?
                else {
                    return Ok(None);
                };
                match (op, lv, rv) {
                    (BinaryOp::Add, PipeVal::Int(a), PipeVal::Int(b)) => {
                        Ok(Some(PipeVal::Int(a.wrapping_add(b))))
                    }
                    (BinaryOp::Add, PipeVal::Float(a), PipeVal::Float(b)) => {
                        Ok(Some(PipeVal::Float(a + b)))
                    }
                    (BinaryOp::Add, PipeVal::Int(a), PipeVal::Float(b)) => {
                        Ok(Some(PipeVal::Float(a as f64 + b)))
                    }
                    (BinaryOp::Add, PipeVal::Float(a), PipeVal::Int(b)) => {
                        Ok(Some(PipeVal::Float(a + b as f64)))
                    }
                    (BinaryOp::Sub, PipeVal::Int(a), PipeVal::Int(b)) => {
                        Ok(Some(PipeVal::Int(a.wrapping_sub(b))))
                    }
                    (BinaryOp::Sub, PipeVal::Float(a), PipeVal::Float(b)) => {
                        Ok(Some(PipeVal::Float(a - b)))
                    }
                    (BinaryOp::Sub, PipeVal::Int(a), PipeVal::Float(b)) => {
                        Ok(Some(PipeVal::Float(a as f64 - b)))
                    }
                    (BinaryOp::Sub, PipeVal::Float(a), PipeVal::Int(b)) => {
                        Ok(Some(PipeVal::Float(a - b as f64)))
                    }
                    (BinaryOp::Mul, PipeVal::Int(a), PipeVal::Int(b)) => {
                        Ok(Some(PipeVal::Int(a.wrapping_mul(b))))
                    }
                    (BinaryOp::Mul, PipeVal::Float(a), PipeVal::Float(b)) => {
                        Ok(Some(PipeVal::Float(a * b)))
                    }
                    (BinaryOp::Mul, PipeVal::Int(a), PipeVal::Float(b)) => {
                        Ok(Some(PipeVal::Float(a as f64 * b)))
                    }
                    (BinaryOp::Mul, PipeVal::Float(a), PipeVal::Int(b)) => {
                        Ok(Some(PipeVal::Float(a * b as f64)))
                    }
                    (BinaryOp::Div, PipeVal::Int(_), PipeVal::Int(0)) => {
                        Err(DovetailError::InvalidArgument("Division by zero".into()))
                    }
                    (BinaryOp::Div, PipeVal::Int(a), PipeVal::Int(b)) => {
                        Ok(Some(PipeVal::Int(a / b)))
                    }
                    (BinaryOp::Div, PipeVal::Float(a), PipeVal::Float(b)) => {
                        Ok(Some(PipeVal::Float(a / b)))
                    }
                    (BinaryOp::Div, PipeVal::Int(a), PipeVal::Float(b)) => {
                        Ok(Some(PipeVal::Float(a as f64 / b)))
                    }
                    (BinaryOp::Div, PipeVal::Float(a), PipeVal::Int(b)) => {
                        Ok(Some(PipeVal::Float(a / b as f64)))
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    // Prepare fact string dictionary if any GROUP BY col is a fact TEXT column
    let mut fact_str_dicts: HashMap<usize, (HashMap<String, u32>, Vec<String>)> = HashMap::new();
    for src in &group_sources {
        if let ColSource::Fact(ci) = *src {
            if fact_entry.schema.columns[ci].data_type == DataType::Text {
                fact_str_dicts.insert(ci, (HashMap::new(), Vec::new()));
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    struct PackedGroupKey {
        null_mask: u8,
        v0: u64,
        v1: u64,
    }

    // STREAMING ZERO-ALLOCATION FACT PROBE + HASH AGGREGATE!
    let mut groups: FxHashMap<PackedGroupKey, Vec<AggAcc>> =
        FxHashMap::with_capacity_and_hasher(64, Default::default());
    let fact_schema = &fact_entry.schema;
    let vis = db.txn_mgr.visibility_guard();
    let mut dim_row_ids = [0u32; 8];
    if built_dims.len() > 8 {
        return Ok(None);
    }

    let mut scan_err: Option<DovetailError> = None;
    let mut needs_older_version = false;
    let mut scanned_rows = 0usize;

    fact_entry.tree.scan_range(None, None, |_k, bytes| {
        if (scanned_rows & 1023) == 0 && dovetail_common::check_query_canceled().is_err() {
            scan_err = Some(DovetailError::QueryCanceled);
            return false;
        }
        scanned_rows += 1;

        let Ok(view) = RowView::new(bytes, fact_schema) else {
            return true;
        };
        if !vis.is_visible(view.xmin(), view.xmax(), snap) {
            needs_older_version = vis.may_have_older_version(view.xmin(), snap);
            return !needs_older_version;
        }
        // 1. Pushed fact filter directly on zero-copy RowView!
        if let Some((col, op, rhs)) = fact_fast_pred {
            let Some(lhs) = view.get_i64(col) else {
                return true;
            };
            let pass = match op {
                BinaryOp::Eq => lhs == rhs,
                BinaryOp::Ne => lhs != rhs,
                BinaryOp::Lt => lhs < rhs,
                BinaryOp::Le => lhs <= rhs,
                BinaryOp::Gt => lhs > rhs,
                BinaryOp::Ge => lhs >= rhs,
                _ => false,
            };
            if !pass {
                return true;
            }
        }

        // 2. Probe every dimension's Bloom Filter + Hash Table in O(1)!
        for (di, dim) in built_dims.iter().enumerate() {
            let Some(fk) = view.get_i64(dim.fact_fk_col) else {
                return true;
            };
            let h = (fk as u64).wrapping_mul(0x517C_C1B7_2722_0A95);
            if !dim.bloom.might_contain_hash(h) {
                return true;
            }
            let Some(&rid) = dim.map.get(&fk) else {
                return true;
            };
            dim_row_ids[di] = rid;
        }

        // 3. Pack up to 2 group-by keys with exact SQL NULL bitmask (ZERO heap allocations!)
        let mut gkey = PackedGroupKey {
            null_mask: 0,
            v0: 0,
            v1: 0,
        };
        for (gi, src) in group_sources.iter().enumerate() {
            let part_opt: Option<u64> = match *src {
                ColSource::Dim { dim_idx, col_idx } => {
                    let rid = dim_row_ids[dim_idx] as usize;
                    if let Some((vec, _)) = built_dims[dim_idx].str_col_ids.get(&col_idx) {
                        vec[rid].map(|id| id as u64)
                    } else if let Some(vec) = built_dims[dim_idx].i64_cols.get(&col_idx) {
                        vec[rid].map(|v| v as u64)
                    } else {
                        None
                    }
                }
                ColSource::Fact(col_idx) => {
                    if let Some((s2id, id2s)) = fact_str_dicts.get_mut(&col_idx) {
                        view.get_str(col_idx).map(|s| {
                            if let Some(&id) = s2id.get(s) {
                                id as u64
                            } else {
                                let id = id2s.len() as u32;
                                id2s.push(s.to_owned());
                                s2id.insert(s.to_owned(), id);
                                id as u64
                            }
                        })
                    } else {
                        view.get_i64(col_idx).map(|v| v as u64)
                    }
                }
            };
            match part_opt {
                Some(part) => {
                    if gi == 0 {
                        gkey.v0 = part;
                    } else {
                        gkey.v1 = part;
                    }
                }
                None => {
                    gkey.null_mask |= 1u8 << gi;
                }
            }
        }

        // 4. Update aggregate accumulators directly in-place!
        let accs = groups
            .entry(gkey)
            .or_insert_with(|| agg_specs.iter().map(|(k, _)| AggAcc::new(*k, false)).collect());

        for ((_, arg_expr), acc) in agg_specs.iter().zip(accs.iter_mut()) {
            match arg_expr {
                None => acc.update(&Value::Int64(1)),
                Some(pe) => match eval_pipe_expr(pe, &view, fact_schema, &dim_row_ids, &built_dims) {
                    Ok(Some(PipeVal::Int(v))) => acc.update(&Value::Int64(v)),
                    Ok(Some(PipeVal::Float(v))) => acc.update(&Value::Float64(v)),
                    Ok(None) => {}
                    Err(e) => {
                        scan_err = Some(e);
                        return false;
                    }
                },
            }
        }
        true
    })?;
    drop(vis);
    if needs_older_version {
        return Ok(None);
    }
    if let Some(e) = scan_err {
        return Err(e);
    }

    // Materialize ONLY the small set of final grouped rows!
    if groups.is_empty() && group_sources.is_empty() {
        let mut row = Vec::with_capacity(proj_items.len());
        let mut agg_i = 0usize;
        for item in &proj_items {
            if let ProjItem::Agg = item {
                row.push(AggAcc::new(agg_specs[agg_i].0, false).finalize());
                agg_i += 1;
            }
        }
        return Ok(Some(QueryResult {
            columns: out_cols,
            rows: vec![row],
            rows_affected: 0,
        }));
    }
    let mut out_rows = Vec::with_capacity(groups.len());
    for (gkey, accs) in groups {
        let mut row = Vec::with_capacity(proj_items.len());
        let mut agg_i = 0usize;
        for item in &proj_items {
            match item {
                ProjItem::GroupCol(gi) => {
                    if (gkey.null_mask & (1u8 << *gi)) != 0 {
                        row.push(Value::Null);
                        continue;
                    }
                    let part = if *gi == 0 { gkey.v0 } else { gkey.v1 };
                    let val = match group_sources[*gi] {
                        ColSource::Dim { dim_idx, col_idx } => {
                            if let Some((_, id2s)) = built_dims[dim_idx].str_col_ids.get(&col_idx) {
                                Value::Text(id2s[part as usize].clone())
                            } else {
                                Value::Int64(part as i64)
                            }
                        }
                        ColSource::Fact(col_idx) => {
                            if let Some((_, id2s)) = fact_str_dicts.get(&col_idx) {
                                Value::Text(id2s[part as usize].clone())
                            } else {
                                Value::Int64(part as i64)
                            }
                        }
                    };
                    row.push(val);
                }
                ProjItem::Agg => {
                    row.push(accs[agg_i].finalize());
                    agg_i += 1;
                }
            }
        }
        out_rows.push(row);
    }

    // Apply ORDER BY / OFFSET / LIMIT
    if !sel.order_by.is_empty() {
        let mut sort_specs = Vec::with_capacity(sel.order_by.len());
        for ob in &sel.order_by {
            let idx = match &ob.expr {
                Expr::Column { name, .. } => out_cols
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(name))
                    .unwrap_or(0),
                Expr::Literal(Literal::Int(p)) if *p >= 1 => (*p as usize) - 1,
                _ => 0,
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

fn extract_fast_i64_pred(
    bf: &BoundExpr,
    entry: &TableEntry,
) -> Option<(usize, BinaryOp, i64)> {
    if let BoundExpr::Binary { left, op, right } = bf {
        if matches!(
            op,
            BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        ) {
            if let (BoundExpr::Column(c), BoundExpr::Literal(Value::Int64(v))) =
                (left.as_ref(), right.as_ref())
            {
                if entry.schema.columns[*c].data_type == DataType::Int64 {
                    return Some((*c, *op, *v));
                }
            }
        }
    }
    None
}

fn extract_simple_i64_equi_join(
    on_expr: &Expr,
    fact_layout: &RowLayout,
    fact_entry: &TableEntry,
    dim_layout: &RowLayout,
    dim_entry: &TableEntry,
) -> Option<(usize, usize)> {
    let Expr::BinaryOp {
        left,
        op: BinaryOp::Eq,
        right,
    } = on_expr
    else {
        return None;
    };
    let (Expr::Column { table: lt, name: ln }, Expr::Column { table: rt, name: rn }) =
        (left.as_ref(), right.as_ref())
    else {
        return None;
    };

    if let (Ok(fc), Ok(dc)) = (
        fact_layout.resolve(lt.as_deref(), ln),
        dim_layout.resolve(rt.as_deref(), rn),
    ) {
        if fact_entry.schema.columns[fc].data_type == DataType::Int64
            && dim_entry.schema.columns[dc].data_type == DataType::Int64
        {
            return Some((fc, dc));
        }
    }
    if let (Ok(dc), Ok(fc)) = (
        dim_layout.resolve(lt.as_deref(), ln),
        fact_layout.resolve(rt.as_deref(), rn),
    ) {
        if fact_entry.schema.columns[fc].data_type == DataType::Int64
            && dim_entry.schema.columns[dc].data_type == DataType::Int64
        {
            return Some((fc, dc));
        }
    }
    None
}

fn expr_has_subquery(e: &Expr) -> bool {
    match e {
        Expr::InSubquery { .. } | Expr::Exists { .. } | Expr::ScalarSubquery(_) => true,
        Expr::BinaryOp { left, right, .. } => expr_has_subquery(left) || expr_has_subquery(right),
        Expr::UnaryOp { expr, .. } | Expr::Cast { expr, .. } | Expr::IsNull { expr, .. } => {
            expr_has_subquery(expr)
        }
        Expr::InList { expr, list, .. } => {
            expr_has_subquery(expr) || list.iter().any(expr_has_subquery)
        }
        Expr::Between {
            expr, low, high, ..
        } => expr_has_subquery(expr) || expr_has_subquery(low) || expr_has_subquery(high),
        Expr::Function { args, .. } => args.iter().any(expr_has_subquery),
        _ => false,
    }
}
