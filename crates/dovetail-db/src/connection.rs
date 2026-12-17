use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::Arc;

use dovetail_common::{DovetailError, Result, TableId, Value};
use dovetail_sql::{parse_sql, DeleteStmt, InsertStmt, Statement, UpdateStmt};
use dovetail_storage::{encode_i64_key, encode_row};
use dovetail_txn::Snapshot;
use dovetail_wal::WalPayload;

use crate::exec::expr::{bind_expr, cast_value, eval_bound, RowLayout};
use crate::{Database, PreparedStatement, QueryResult};

enum SessionUndo {
    DeleteInserted {
        table_id: TableId,
        key: Vec<u8>,
    },
    RestorePrevious {
        table_id: TableId,
        key: Vec<u8>,
        prev_bytes: Vec<u8>,
        pushed_to_version_store: bool,
    },
}

struct ActiveSessionTxn {
    snapshot: Snapshot,
    locked_keys: Vec<(TableId, Vec<u8>)>,
    undo_log: Vec<SessionUndo>,
    wal_ops: Vec<WalPayload>,
}

/// Stateful SQL Session / Connection supporting explicit SQL `BEGIN`, `COMMIT`, `ROLLBACK`
/// with full ACID Snapshot Isolation MVCC, read-your-own-writes, and automatic rollback on `Drop`.
pub struct Connection {
    db: Arc<Database>,
    active: Option<ActiveSessionTxn>,
}

impl Connection {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db, active: None }
    }

    pub fn database(&self) -> &Arc<Database> {
        &self.db
    }

    pub fn in_transaction(&self) -> bool {
        self.active.is_some()
    }

    /// Starts an explicit MVCC Snapshot Isolation transaction (`BEGIN`).
    pub fn begin(&mut self) -> Result<()> {
        if self.active.is_some() {
            return Err(DovetailError::TxnAborted(
                "Transaction already active on this connection".into(),
            ));
        }
        let snapshot = self.db.txn_mgr.begin();
        self.active = Some(ActiveSessionTxn {
            snapshot,
            locked_keys: Vec::new(),
            undo_log: Vec::new(),
            wal_ops: Vec::new(),
        });
        Ok(())
    }

    /// Atomically commits the active transaction via Group Commit WAL (`COMMIT`).
    pub fn commit(&mut self) -> Result<()> {
        let Some(tx) = self.active.take() else {
            return Err(DovetailError::TxnAborted("No active transaction to commit".into()));
        };
        if !tx.wal_ops.is_empty() {
            self.db.flush_json_dict_if_dirty()?;
            let _ = self
                .db
                .wal
                .append_batch_and_commit(tx.snapshot.txn_id, &tx.wal_ops)?;
        }
        self.db.txn_mgr.commit(tx.snapshot.txn_id);
        self.db
            .lock_mgr
            .release_all(tx.snapshot.txn_id, &tx.locked_keys);

        if !tx.undo_log.is_empty() {
            let wm = self.db.txn_mgr.oldest_active_read_ts();
            let _ = self.db.version_store.gc(wm, &self.db.txn_mgr);
        }
        self.db.maybe_auto_checkpoint();
        Ok(())
    }

    /// Rolls back all uncommitted mutations and restores secondary indexes (`ROLLBACK`).
    pub fn rollback(&mut self) -> Result<()> {
        let Some(mut tx) = self.active.take() else {
            return Err(DovetailError::TxnAborted("No active transaction to rollback".into()));
        };
        self.rollback_state(&mut tx);
        Ok(())
    }

    fn rollback_state(&self, tx: &mut ActiveSessionTxn) {
        let cur_lsn = self.db.wal.current_lsn();
        while let Some(entry) = tx.undo_log.pop() {
            match entry {
                SessionUndo::DeleteInserted { table_id, key } => {
                    if let Ok(tbl) = self.db.get_table(table_id) {
                        let cur_row = tbl.tree.get(&key).ok().flatten();
                        let _ = tbl.tree.delete(&key, cur_lsn);
                        if key.len() == 8 {
                            if let Some(ref cb) = cur_row {
                                let mut pk_be = [0u8; 8];
                                pk_be.copy_from_slice(&key);
                                let idxs = tbl
                                    .json_indexes
                                    .read()
                                    .unwrap()
                                    .values()
                                    .cloned()
                                    .collect::<Vec<_>>();
                                for idx in idxs {
                                    let _ = idx.unindex_row(&tbl.schema, &pk_be, cb, cur_lsn);
                                }
                            }
                        }
                    }
                }
                SessionUndo::RestorePrevious {
                    table_id,
                    key,
                    prev_bytes,
                    pushed_to_version_store,
                } => {
                    if pushed_to_version_store {
                        let _ = self.db.version_store.pop_version_by_xmax(
                            table_id,
                            &key,
                            tx.snapshot.txn_id,
                        );
                    }
                    if let Ok(tbl) = self.db.get_table(table_id) {
                        let cur_row = tbl.tree.get(&key).ok().flatten();
                        let _ = tbl.tree.insert(&key, &prev_bytes, cur_lsn, true);
                        if key.len() == 8 {
                            let mut pk_be = [0u8; 8];
                            pk_be.copy_from_slice(&key);
                            let idxs = tbl
                                .json_indexes
                                .read()
                                .unwrap()
                                .values()
                                .cloned()
                                .collect::<Vec<_>>();
                            for idx in idxs {
                                if let Some(ref cb) = cur_row {
                                    let _ = idx.unindex_row(&tbl.schema, &pk_be, cb, cur_lsn);
                                }
                                let _ = idx.index_row(&tbl.schema, &pk_be, &prev_bytes, cur_lsn);
                            }
                        }
                    }
                }
            }
        }
        self.db.txn_mgr.abort(tx.snapshot.txn_id);
        self.db
            .lock_mgr
            .release_all(tx.snapshot.txn_id, &tx.locked_keys);
    }

    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        self.db.prepare(sql)
    }

    pub fn execute_sql(&mut self, sql: &str) -> Result<QueryResult> {
        self.execute_sql_params(sql, &[])
    }

    pub fn execute_sql_params(&mut self, sql: &str, params: &[Value]) -> Result<QueryResult> {
        let stmt = parse_sql(sql)?;
        self.execute_stmt(&stmt, params)
    }

    pub fn execute_prepared(
        &mut self,
        prepared: &PreparedStatement,
        params: &[Value],
    ) -> Result<QueryResult> {
        self.execute_stmt(&prepared.stmt, params)
    }

    pub fn execute_stmt(&mut self, stmt: &Statement, params: &[Value]) -> Result<QueryResult> {
        match stmt {
            Statement::Begin => {
                self.begin()?;
                return Ok(QueryResult::empty(0));
            }
            Statement::Commit => {
                self.commit()?;
                return Ok(QueryResult::empty(0));
            }
            Statement::Rollback => {
                self.rollback()?;
                return Ok(QueryResult::empty(0));
            }
            _ => {}
        }

        // If no explicit transaction is active, execute via fast autocommit path on Database.
        if self.active.is_none() {
            return self.db.execute_stmt(stmt, params);
        }

        // Inside an active MVCC transaction!
        match stmt {
            Statement::Select(sel) => {
                let snap = self.active.as_ref().unwrap().snapshot;
                self.db.exec_select_at_snapshot(sel, params, &snap)
            }
            Statement::Insert(ins) => self.exec_insert_in_txn(ins, params),
            Statement::Update(upd) => self.exec_update_in_txn(upd, params),
            Statement::Delete(del) => self.exec_delete_in_txn(del, params),
            other => self.db.execute_stmt(other, params),
        }
    }

    fn put_row_in_active_txn(&mut self, table_id: TableId, pk: i64, values: &[Value]) -> Result<()> {
        self.db.ensure_writable()?;
        let entry = self.db.get_table(table_id)?;
        let key = encode_i64_key(pk);
        let key_vec = key.to_vec();
        let snap = self.active.as_ref().unwrap().snapshot;

        self.db.lock_mgr.try_lock(table_id, &key, snap.txn_id)?;
        self.active
            .as_mut()
            .unwrap()
            .locked_keys
            .push((table_id, key_vec.clone()));

        let existing = entry.tree.get(&key)?;
        let prev_for_unindex = existing.clone();
        if let Some(prev_bytes) = existing {
            if prev_bytes.len() >= 16 {
                let prev_xmin = u64::from_le_bytes(prev_bytes[0..8].try_into().unwrap());
                let prev_xmax = u64::from_le_bytes(prev_bytes[8..16].try_into().unwrap());
                if self.db.txn_mgr.has_write_conflict(prev_xmin, &snap)
                    || (prev_xmax != 0 && self.db.txn_mgr.has_write_conflict(prev_xmax, &snap))
                {
                    return Err(DovetailError::TxnAborted(
                        "Snapshot Isolation write-write conflict (First-Committer-Wins)".into(),
                    ));
                }
                let push_vs = prev_xmin != snap.txn_id && prev_xmax == 0;
                if push_vs {
                    self.db.version_store.push_old_version(
                        table_id,
                        &key,
                        prev_xmin,
                        snap.txn_id,
                        prev_bytes.clone(),
                    );
                }
                self.active
                    .as_mut()
                    .unwrap()
                    .undo_log
                    .push(SessionUndo::RestorePrevious {
                        table_id,
                        key: key_vec.clone(),
                        prev_bytes,
                        pushed_to_version_store: push_vs,
                    });
            }
        } else {
            self.active
                .as_mut()
                .unwrap()
                .undo_log
                .push(SessionUndo::DeleteInserted {
                    table_id,
                    key: key_vec.clone(),
                });
        }

        let mut row_buf = Vec::with_capacity(entry.schema.payload_arena_offset + 64);
        encode_row(&entry.schema, snap.txn_id, 0, values, &mut row_buf)?;

        let old_root = entry.tree.root_page_id();
        let cur_lsn = self.db.wal.current_lsn();
        entry.tree.insert(&key, &row_buf, cur_lsn, true)?;
        let new_root = entry.tree.root_page_id();
        if new_root != old_root {
            self.db.persist_table_root(&entry, new_root, cur_lsn)?;
        }

        let idxs = entry
            .json_indexes
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for idx in idxs {
            if let Some(ref old_b) = prev_for_unindex {
                idx.unindex_row(&entry.schema, &key, old_b, cur_lsn)?;
            }
            idx.index_row(&entry.schema, &key, &row_buf, cur_lsn)?;
        }

        self.active
            .as_mut()
            .unwrap()
            .wal_ops
            .push(WalPayload::PutRow {
                table_id,
                key: key_vec,
                value: row_buf,
            });
        Ok(())
    }

    fn delete_row_in_active_txn(&mut self, table_id: TableId, pk: i64) -> Result<bool> {
        self.db.ensure_writable()?;
        let entry = self.db.get_table(table_id)?;
        let key = encode_i64_key(pk);
        let key_vec = key.to_vec();
        let snap = self.active.as_ref().unwrap().snapshot;

        self.db.lock_mgr.try_lock(table_id, &key, snap.txn_id)?;
        self.active
            .as_mut()
            .unwrap()
            .locked_keys
            .push((table_id, key_vec.clone()));

        let Some(existing) = entry.tree.get(&key)? else {
            return Ok(false);
        };
        if existing.len() < 16 {
            return Ok(false);
        }
        let prev_xmin = u64::from_le_bytes(existing[0..8].try_into().unwrap());
        let prev_xmax = u64::from_le_bytes(existing[8..16].try_into().unwrap());
        if self.db.txn_mgr.has_write_conflict(prev_xmin, &snap)
            || (prev_xmax != 0 && self.db.txn_mgr.has_write_conflict(prev_xmax, &snap))
        {
            return Err(DovetailError::TxnAborted(
                "Snapshot Isolation write-write conflict on DELETE".into(),
            ));
        }
        if !self.db.txn_mgr.is_visible(prev_xmin, prev_xmax, &snap) {
            return Ok(false);
        }

        let mut tombstoned = existing.clone();
        tombstoned[8..16].copy_from_slice(&snap.txn_id.to_le_bytes());

        let cur_lsn = self.db.wal.current_lsn();
        let prev_for_unindex = existing.clone();
        self.active
            .as_mut()
            .unwrap()
            .undo_log
            .push(SessionUndo::RestorePrevious {
                table_id,
                key: key_vec.clone(),
                prev_bytes: existing,
                pushed_to_version_store: false,
            });

        entry.tree.insert(&key, &tombstoned, cur_lsn, true)?;
        let idxs = entry
            .json_indexes
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for idx in idxs {
            idx.unindex_row(&entry.schema, &key, &prev_for_unindex, cur_lsn)?;
        }
        self.active
            .as_mut()
            .unwrap()
            .wal_ops
            .push(WalPayload::DeleteRow {
                table_id,
                key: key_vec,
            });
        Ok(true)
    }

    fn exec_insert_in_txn(&mut self, ins: &InsertStmt, params: &[Value]) -> Result<QueryResult> {
        let tid = self.db.table_id(&ins.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", ins.table_name))
        })?;
        let entry = self.db.get_table(tid)?;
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

        let mut count = 0u64;
        for row_exprs in &ins.values {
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
                let raw_val = eval_bound(&bound, &[], self.db.json_dict())?;
                let target_dt = schema.columns[target_col].data_type;
                row_vals[target_col] = if matches!(raw_val, Value::Null) {
                    Value::Null
                } else if raw_val.data_type() == Some(target_dt) {
                    raw_val
                } else {
                    cast_value(raw_val, target_dt, self.db.json_dict())?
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
                        "Primary key must be an integer".into(),
                    ));
                }
            };
            self.db.enforce_unique_constraints(&entry, pk, &row_vals)?;
            self.put_row_in_active_txn(tid, pk, &row_vals)?;
            count += 1;
        }
        Ok(QueryResult::empty(count))
    }

    fn exec_update_in_txn(&mut self, upd: &UpdateStmt, params: &[Value]) -> Result<QueryResult> {
        let tid = self.db.table_id(&upd.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", upd.table_name))
        })?;
        let entry = self.db.get_table(tid)?;
        let layout = RowLayout::from_schema(&upd.table_name, &entry.schema);
        let snap = self.active.as_ref().unwrap().snapshot;

        let matched = self.db.scan_table_rows_with_filter(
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

        let mut affected = 0u64;
        for mut row in matched {
            for (col_idx, dt, be) in &bound_assigns {
                let raw = eval_bound(be, &row, self.db.json_dict())?;
                row[*col_idx] = if matches!(raw, Value::Null) {
                    Value::Null
                } else if raw.data_type() == Some(*dt) {
                    raw
                } else {
                    cast_value(raw, *dt, self.db.json_dict())?
                };
            }
            if let Value::Int64(pk) = row[entry.schema.primary_key_col] {
                self.db.enforce_unique_constraints(&entry, pk, &row)?;
                self.put_row_in_active_txn(tid, pk, &row)?;
                affected += 1;
            }
        }
        Ok(QueryResult::empty(affected))
    }

    fn exec_delete_in_txn(&mut self, del: &DeleteStmt, params: &[Value]) -> Result<QueryResult> {
        let tid = self.db.table_id(&del.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", del.table_name))
        })?;
        let entry = self.db.get_table(tid)?;
        let layout = RowLayout::from_schema(&del.table_name, &entry.schema);
        let snap = self.active.as_ref().unwrap().snapshot;

        let matched = self.db.scan_table_rows_with_filter(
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
                if self.delete_row_in_active_txn(tid, pk)? {
                    deleted += 1;
                }
            }
        }
        Ok(QueryResult::empty(deleted))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(mut tx) = self.active.take() {
            self.rollback_state(&mut tx);
        }
    }
}
