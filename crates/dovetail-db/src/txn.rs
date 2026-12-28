//! Transactions without SQL.

use dovetail_common::{DovetailError, Result, TableId, TxnId, Value};
use dovetail_storage::encode_i64_key;

use crate::tx::{Put, Tx};
use crate::Database;

/// An explicit transaction with snapshot isolation: readers and writers never block each other, and a
/// change of a row that somebody else has changed since the transaction began is an error.
///
/// Rolls back when it is dropped without [`Transaction::commit`].
pub struct Transaction<'a> {
    db: &'a Database,
    tx: Option<Tx>,
}

impl<'a> Transaction<'a> {
    pub(crate) fn new(db: &'a Database) -> Self {
        Self { db, tx: Some(Tx::begin(db)) }
    }

    fn tx(&self) -> &Tx {
        self.tx.as_ref().expect("only commit and rollback take it, with the transaction")
    }

    pub fn txn_id(&self) -> TxnId {
        self.tx().id()
    }

    pub fn read_ts(&self) -> u64 {
        self.tx().snapshot.read_ts
    }

    /// Runs one change, which happens completely or not at all.
    fn change<R>(&mut self, change: impl FnOnce(&Database, &mut Tx) -> Result<R>) -> Result<R> {
        let db = self.db;
        let _op = db.ops.enter();
        let tx = self.tx.as_mut().expect("only commit and rollback take it, with the transaction");
        let mark = tx.mark();
        let result = change(db, tx);
        if result.is_err() {
            tx.undo_to(db, mark);
        }
        result
    }

    /// Inserts a row or replaces the one with the same key.
    pub fn put_row_i64(&mut self, table_id: TableId, pk: i64, values: &[Value]) -> Result<()> {
        self.change(|db, tx| match tx.put(db, &db.get_table(table_id)?, encode_i64_key(pk), values, true)? {
            Put::Done(same) if same.is_empty() => Ok(()),
            _ => Err(DovetailError::DuplicateKey),
        })
    }

    pub fn delete_row_i64(&mut self, table_id: TableId, pk: i64) -> Result<bool> {
        self.change(|db, tx| tx.delete(db, &db.get_table(table_id)?, encode_i64_key(pk)))
    }

    pub fn get_row_i64(&self, table_id: TableId, pk: i64) -> Result<Option<Vec<Value>>> {
        let _op = self.db.ops.enter();
        let entry = self.db.get_table(table_id)?;
        self.db.read_row(&entry, &encode_i64_key(pk), &self.tx().snapshot, |row| row.decode_all())
    }

    pub fn fast_get_i64_col(&self, table_id: TableId, pk: i64, col_idx: usize) -> Result<Option<i64>> {
        let _op = self.db.ops.enter();
        let entry = self.db.get_table(table_id)?;
        self.db.fast_get_at_snapshot(&entry, &encode_i64_key(pk), col_idx, &self.tx().snapshot)
    }

    pub fn scan_filter_sum_i64(
        &self,
        table_id: TableId,
        filter_col: usize,
        min_exclusive: i64,
        sum_col: usize,
    ) -> Result<(u64, i64)> {
        let _op = self.db.ops.enter();
        let entry = self.db.get_table(table_id)?;
        self.db.filter_sum_at_snapshot(&entry, filter_col, min_exclusive, sum_col, &self.tx().snapshot)
    }

    pub fn commit(mut self) -> Result<()> {
        let _op = self.db.ops.enter();
        match self.tx.take() {
            Some(tx) => tx.commit(self.db),
            None => Ok(()),
        }
    }

    pub fn rollback(self) -> Result<()> {
        drop(self);
        Ok(())
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _op = self.db.ops.enter();
            tx.rollback(self.db);
        }
    }
}
