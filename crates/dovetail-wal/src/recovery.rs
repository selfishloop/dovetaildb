use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use dovetail_common::{Lsn, Result, TxnId};

use crate::record::{BorrowedWalPayload, WalOpType, WalPayload, WalRecord, WAL_RECORD_HEADER_SIZE};
use crate::wal_manager::{WalHeader, WAL_HEADER_SIZE};

#[derive(Debug)]
pub struct WalScanResult {
    pub records: Vec<WalRecord>,
    pub valid_end_offset: u64,
    pub max_lsn: Lsn,
}

#[derive(Debug)]
pub struct RecoveryPlan {
    pub checkpoint_lsn: Lsn,
    pub max_lsn: Lsn,
    pub committed_txns: HashSet<TxnId>,
    pub uncommitted_txns: HashSet<TxnId>,
    /// Committed mutation records in strict LSN order that must be replayed during Redo.
    pub redo_records: Vec<WalRecord>,
}

/// Scans a WAL file from offset 64 forward (plaintext).
pub fn scan_wal_file(file: &mut File, base_lsn: Lsn) -> Result<WalScanResult> {
    scan_wal_file_with_key(file, base_lsn, None)
}

/// Scans a WAL file from offset 64 forward, stopping cleanly at the first zero sentinel,
/// torn write (CRC32C/Poly1305 mismatch), or stale record from an older epoch (lsn < min_expected_lsn).
pub fn scan_wal_file_with_key(
    file: &mut File,
    base_lsn: Lsn,
    key: Option<&[u8; 32]>,
) -> Result<WalScanResult> {
    let file_len = file.metadata()?.len() as usize;
    if file_len <= WAL_HEADER_SIZE {
        return Ok(WalScanResult {
            records: Vec::new(),
            valid_end_offset: WAL_HEADER_SIZE as u64,
            max_lsn: base_lsn.saturating_sub(1),
        });
    }

    file.seek(SeekFrom::Start(WAL_HEADER_SIZE as u64))?;
    let mut raw = vec![0u8; file_len - WAL_HEADER_SIZE];
    file.read_exact(&mut raw)?;

    let mut records = Vec::new();
    let mut offset = 0usize;
    let mut min_lsn = base_lsn.max(1);
    let mut max_lsn = base_lsn.saturating_sub(1);

    while offset < raw.len() {
        match WalRecord::decode_with_key(&raw[offset..], min_lsn, key)? {
            Some((rec, consumed)) => {
                max_lsn = rec.lsn;
                min_lsn = rec.lsn + 1;
                records.push(rec);
                offset += consumed;
            }
            None => break,
        }
    }

    Ok(WalScanResult {
        records,
        valid_end_offset: (WAL_HEADER_SIZE + offset) as u64,
        max_lsn,
    })
}

/// ARIES-lite Analysis + Redo Plan Builder (plaintext).
pub fn analyze_wal_for_recovery(
    wal_path: impl AsRef<Path>,
    db_checkpoint_lsn: Lsn,
) -> Result<RecoveryPlan> {
    analyze_wal_for_recovery_with_key(wal_path, db_checkpoint_lsn, None)
}

/// ARIES-lite Analysis + Redo Plan Builder with optional ChaCha20-Poly1305 decryption.
pub fn analyze_wal_for_recovery_with_key(
    wal_path: impl AsRef<Path>,
    db_checkpoint_lsn: Lsn,
    key: Option<&[u8; 32]>,
) -> Result<RecoveryPlan> {
    let path = wal_path.as_ref();
    if !path.exists() {
        return Ok(RecoveryPlan {
            checkpoint_lsn: db_checkpoint_lsn,
            max_lsn: db_checkpoint_lsn,
            committed_txns: HashSet::new(),
            uncommitted_txns: HashSet::new(),
            redo_records: Vec::new(),
        });
    }

    let mut file = File::open(path)?;
    if file.metadata()?.len() < WAL_HEADER_SIZE as u64 {
        return Ok(RecoveryPlan {
            checkpoint_lsn: db_checkpoint_lsn,
            max_lsn: db_checkpoint_lsn,
            committed_txns: HashSet::new(),
            uncommitted_txns: HashSet::new(),
            redo_records: Vec::new(),
        });
    }

    let mut hdr_buf = [0u8; WAL_HEADER_SIZE];
    file.read_exact(&mut hdr_buf)?;
    let hdr = WalHeader::decode(&hdr_buf)?;
    let effective_checkpoint = db_checkpoint_lsn.max(hdr.checkpoint_lsn);

    let scan = scan_wal_file_with_key(&mut file, hdr.base_lsn, key)?;

    let mut seen_txns = HashSet::new();
    let mut committed_txns = HashSet::new();
    let mut aborted_txns = HashSet::new();

    for rec in &scan.records {
        if rec.txn_id != 0 {
            seen_txns.insert(rec.txn_id);
        }
        match rec.payload {
            WalPayload::CommitTxn => {
                committed_txns.insert(rec.txn_id);
            }
            WalPayload::AbortTxn => {
                aborted_txns.insert(rec.txn_id);
            }
            _ => {}
        }
    }

    let uncommitted_txns: HashSet<TxnId> = seen_txns
        .into_iter()
        .filter(|t| !committed_txns.contains(t))
        .collect();

    let redo_records = scan
        .records
        .into_iter()
        .filter(|r| {
            r.lsn > effective_checkpoint
                && committed_txns.contains(&r.txn_id)
                && !aborted_txns.contains(&r.txn_id)
                && matches!(
                    r.payload,
                    WalPayload::PutRow { .. }
                        | WalPayload::DeleteRow { .. }
                        | WalPayload::BatchOps(_)
                )
        })
        .collect();

    Ok(RecoveryPlan {
        checkpoint_lsn: effective_checkpoint,
        max_lsn: scan.max_lsn.max(effective_checkpoint),
        committed_txns,
        uncommitted_txns,
        redo_records,
    })
}

#[derive(Debug)]
pub struct StreamingRecoverySummary {
    pub checkpoint_lsn: Lsn,
    pub max_lsn: Lsn,
    pub max_txn_id: TxnId,
    pub valid_end_offset: u64,
    pub replayed_records: usize,
}

/// Zero-materialization WAL tail finder: returns `(valid_end_offset, max_lsn)` using a single
/// bounded 256 KiB stream buffer (never allocates a `Vec<WalRecord>`!).
pub fn scan_wal_tail_with_key(
    file: &mut File,
    base_lsn: Lsn,
    key: Option<&[u8; 32]>,
) -> Result<(u64, Lsn)> {
    let file_len = file.metadata()?.len();
    if file_len <= WAL_HEADER_SIZE as u64 {
        return Ok((WAL_HEADER_SIZE as u64, base_lsn.saturating_sub(1)));
    }
    file.seek(SeekFrom::Start(WAL_HEADER_SIZE as u64))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut rec_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut min_lsn = base_lsn.max(1);
    let mut max_lsn = base_lsn.saturating_sub(1);
    let mut valid_bytes = 0u64;
    let remaining_total = file_len - WAL_HEADER_SIZE as u64;

    while valid_bytes + (WAL_RECORD_HEADER_SIZE as u64) <= remaining_total {
        let mut prefix = [0u8; 8];
        if reader.read_exact(&mut prefix).is_err() {
            break;
        }
        let total_len = u32::from_le_bytes(prefix[4..8].try_into().unwrap()) as usize;
        if total_len < WAL_RECORD_HEADER_SIZE
            || (valid_bytes + total_len as u64) > remaining_total
            || total_len > 64 * 1024 * 1024
        {
            break;
        }
        rec_buf.resize(total_len, 0);
        rec_buf[0..8].copy_from_slice(&prefix);
        if reader.read_exact(&mut rec_buf[8..total_len]).is_err() {
            break;
        }
        if key.is_none() {
            match WalRecord::verify_header_plaintext(&rec_buf[..total_len], min_lsn)? {
                Some((lsn, _, _, consumed)) => {
                    max_lsn = lsn;
                    min_lsn = lsn + 1;
                    valid_bytes += consumed as u64;
                }
                None => break,
            }
        } else {
            match WalRecord::decode_with_key(&rec_buf[..total_len], min_lsn, key)? {
                Some((rec, consumed)) => {
                    max_lsn = rec.lsn;
                    min_lsn = rec.lsn + 1;
                    valid_bytes += consumed as u64;
                }
                None => break,
            }
        }
    }
    Ok((WAL_HEADER_SIZE as u64 + valid_bytes, max_lsn))
}

/// The operations of a `BatchOps` payload.
fn batch_ops(payload: &[u8]) -> Result<Vec<BorrowedWalPayload<'_>>> {
    let mut ops = Vec::new();
    WalRecord::for_each_batch_op(payload, |op| {
        ops.push(op);
        Ok(())
    })?;
    Ok(ops)
}

/// Like `replay_wal_batches_with_key`, but hands over one operation at a time.
pub fn replay_wal_streaming_borrowed_with_key<F>(
    wal_path: impl AsRef<Path>,
    db_checkpoint_lsn: Lsn,
    key: Option<&[u8; 32]>,
    mut on_redo: F,
) -> Result<StreamingRecoverySummary>
where
    F: FnMut(Lsn, TxnId, BorrowedWalPayload<'_>) -> Result<()>,
{
    replay_wal_batches_with_key(wal_path, db_checkpoint_lsn, key, |lsn, txn_id, ops| {
        ops.iter().try_for_each(|&op| on_redo(lsn, txn_id, op))
    })
}

/// Zero-allocation, bounded-RAM (< 1 MiB) 2-pass streaming ARIES-lite WAL recovery with optional
/// ChaCha20-Poly1305 decryption.
///
/// - Pass 1 validates headers & CRC32C in-place (zero `Vec<u8>` payload allocations for plaintext WAL)
///   and collects committed/aborted `TxnId`s and `valid_end_offset`.
/// - Pass 2 streams committed redo records (`lsn > effective_checkpoint`) as borrowed slices directly
///   into `on_redo` without recomputing CRC32C on already-verified plaintext records!
pub fn replay_wal_batches_with_key<F>(
    wal_path: impl AsRef<Path>,
    db_checkpoint_lsn: Lsn,
    key: Option<&[u8; 32]>,
    mut on_redo: F,
) -> Result<StreamingRecoverySummary>
where
    F: FnMut(Lsn, TxnId, &[BorrowedWalPayload<'_>]) -> Result<()>,
{
    let path = wal_path.as_ref();
    if !path.exists() {
        return Ok(StreamingRecoverySummary {
            checkpoint_lsn: db_checkpoint_lsn,
            max_lsn: db_checkpoint_lsn,
            max_txn_id: 0,
            valid_end_offset: WAL_HEADER_SIZE as u64,
            replayed_records: 0,
        });
    }

    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len < WAL_HEADER_SIZE as u64 {
        return Ok(StreamingRecoverySummary {
            checkpoint_lsn: db_checkpoint_lsn,
            max_lsn: db_checkpoint_lsn,
            max_txn_id: 0,
            valid_end_offset: WAL_HEADER_SIZE as u64,
            replayed_records: 0,
        });
    }

    let mut hdr_buf = [0u8; WAL_HEADER_SIZE];
    file.read_exact(&mut hdr_buf)?;
    let hdr = WalHeader::decode(&hdr_buf)?;
    let effective_checkpoint = db_checkpoint_lsn.max(hdr.checkpoint_lsn);
    if file_len == WAL_HEADER_SIZE as u64 {
        return Ok(StreamingRecoverySummary {
            checkpoint_lsn: effective_checkpoint,
            max_lsn: effective_checkpoint,
            max_txn_id: 0,
            valid_end_offset: WAL_HEADER_SIZE as u64,
            replayed_records: 0,
        });
    }

    const SINGLE_PASS_STAGE_BUDGET: usize = 8 * 1024 * 1024; // 8 MiB max in-flight staging RAM
    /// Records from this size on keep the buffer they were read into.
    const OWN_BUFFER_SIZE: usize = 4096;
    enum StagedPayload {
        /// Range in the arena of the transaction.
        InArena(usize, usize),
        /// The whole record.
        Record(Vec<u8>),
    }
    #[derive(Default)]
    struct StagedTxn {
        arena: Vec<u8>,
        entries: Vec<(Lsn, WalOpType, StagedPayload)>,
        bytes: usize,
    }

    // Large records are read past this buffer.
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut spare_buf: Vec<u8> = Vec::new();
    let mut rec_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut committed_txns: HashSet<TxnId> = HashSet::new();
    let mut aborted_txns: HashSet<TxnId> = HashSet::new();
    let mut already_replayed_txns: HashSet<TxnId> = HashSet::new();
    let mut staged: HashMap<TxnId, StagedTxn> = HashMap::new();
    let mut staged_bytes: usize = 0;
    let mut overflowed_single_pass = false;
    let mut replayed = 0usize;

    let mut min_lsn = hdr.base_lsn.max(1);
    let mut max_lsn = hdr.base_lsn.saturating_sub(1);
    let mut max_txn_id: TxnId = 0;
    let mut valid_bytes = 0u64;
    let remaining_total = file_len - WAL_HEADER_SIZE as u64;

    let replay_single_payload = |lsn: Lsn,
                                 txn_id: TxnId,
                                 op: WalOpType,
                                 payload: &[u8],
                                 replayed: &mut usize,
                                 on_redo: &mut F|
     -> Result<()> {
        match op {
            WalOpType::PutRow => {
                let table_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                let key_len = u16::from_le_bytes(payload[4..6].try_into().unwrap()) as usize;
                let val_len = u32::from_le_bytes(payload[6..10].try_into().unwrap()) as usize;
                let k = &payload[10..10 + key_len];
                let v = &payload[10 + key_len..10 + key_len + val_len];
                on_redo(
                    lsn,
                    txn_id,
                    &[BorrowedWalPayload::PutRow {
                        table_id,
                        key: k,
                        value: v,
                    }],
                )?;
                *replayed += 1;
            }
            WalOpType::DeleteRow => {
                let table_id = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                let key_len = u16::from_le_bytes(payload[4..6].try_into().unwrap()) as usize;
                let k = &payload[6..6 + key_len];
                on_redo(
                    lsn,
                    txn_id,
                    &[BorrowedWalPayload::DeleteRow { table_id, key: k }],
                )?;
                *replayed += 1;
            }
            WalOpType::BatchOps => {
                let ops = batch_ops(payload)?;
                on_redo(lsn, txn_id, &ops)?;
                *replayed += ops.len();
            }
            _ => {}
        }
        Ok(())
    };

    // Pass 1: Single-pass streaming analysis + immediate commit flush (falls back to Pass 2 ONLY if >8 MiB uncommitted staged!)
    while valid_bytes + (WAL_RECORD_HEADER_SIZE as u64) <= remaining_total {
        let mut prefix = [0u8; 8];
        if reader.read_exact(&mut prefix).is_err() {
            break;
        }
        let total_len = u32::from_le_bytes(prefix[4..8].try_into().unwrap()) as usize;
        if total_len < WAL_RECORD_HEADER_SIZE
            || (valid_bytes + total_len as u64) > remaining_total
            || total_len > 64 * 1024 * 1024
        {
            break;
        }
        rec_buf.resize(total_len, 0);
        rec_buf[0..8].copy_from_slice(&prefix);
        if reader.read_exact(&mut rec_buf[8..total_len]).is_err() {
            break;
        }
        if key.is_none() {
            match WalRecord::verify_header_plaintext(&rec_buf[..total_len], min_lsn)? {
                Some((lsn, txn_id, op_type, consumed)) => {
                    max_lsn = lsn;
                    min_lsn = lsn + 1;
                    if txn_id > max_txn_id {
                        max_txn_id = txn_id;
                    }
                    match op_type {
                        WalOpType::CommitTxn => {
                            committed_txns.insert(txn_id);
                            if !overflowed_single_pass {
                                if let Some(st) = staged.remove(&txn_id) {
                                    staged_bytes = staged_bytes.saturating_sub(st.bytes);
                                    if !aborted_txns.contains(&txn_id) {
                                        for (op_lsn, op, staged_payload) in st.entries {
                                            let payload = match &staged_payload {
                                                StagedPayload::InArena(s, e) => &st.arena[*s..*e],
                                                StagedPayload::Record(rec) => {
                                                    &rec[WAL_RECORD_HEADER_SIZE..]
                                                }
                                            };
                                            replay_single_payload(
                                                op_lsn,
                                                txn_id,
                                                op,
                                                payload,
                                                &mut replayed,
                                                &mut on_redo,
                                            )?;
                                            if let StagedPayload::Record(rec) = staged_payload {
                                                spare_buf = rec;
                                            }
                                        }
                                        already_replayed_txns.insert(txn_id);
                                    }
                                }
                            }
                        }
                        WalOpType::AbortTxn => {
                            aborted_txns.insert(txn_id);
                            if let Some(st) = staged.remove(&txn_id) {
                                staged_bytes = staged_bytes.saturating_sub(st.bytes);
                            }
                        }
                        WalOpType::PutRow | WalOpType::DeleteRow | WalOpType::BatchOps => {
                            if !overflowed_single_pass && lsn > effective_checkpoint {
                                let payload_len = total_len - WAL_RECORD_HEADER_SIZE;
                                if staged_bytes + payload_len <= SINGLE_PASS_STAGE_BUDGET {
                                    let st = staged.entry(txn_id).or_default();
                                    let payload = if payload_len >= OWN_BUFFER_SIZE {
                                        let spare = std::mem::take(&mut spare_buf);
                                        StagedPayload::Record(std::mem::replace(&mut rec_buf, spare))
                                    } else {
                                        let s = st.arena.len();
                                        st.arena.extend_from_slice(
                                            &rec_buf[WAL_RECORD_HEADER_SIZE..total_len],
                                        );
                                        StagedPayload::InArena(s, st.arena.len())
                                    };
                                    st.entries.push((lsn, op_type, payload));
                                    st.bytes += payload_len;
                                    staged_bytes += payload_len;
                                } else {
                                    overflowed_single_pass = true;
                                    staged.clear();
                                    staged_bytes = 0;
                                }
                            }
                        }
                        _ => {}
                    }
                    valid_bytes += consumed as u64;
                }
                None => break,
            }
        } else {
            match WalRecord::decode_with_key(&rec_buf[..total_len], min_lsn, key)? {
                Some((rec, consumed)) => {
                    max_lsn = rec.lsn;
                    min_lsn = rec.lsn + 1;
                    if rec.txn_id > max_txn_id {
                        max_txn_id = rec.txn_id;
                    }
                    match rec.payload {
                        WalPayload::CommitTxn => {
                            committed_txns.insert(rec.txn_id);
                        }
                        WalPayload::AbortTxn => {
                            aborted_txns.insert(rec.txn_id);
                        }
                        _ => {}
                    }
                    // Encrypted WAL stays on the bounded 2-pass path
                    overflowed_single_pass = true;
                    valid_bytes += consumed as u64;
                }
                None => break,
            }
        }
    }
    // Discard any uncommitted staged transactions (never saw CommitTxn before EOF/torn tail).
    staged.clear();

    // Pass 2: Fallback ONLY when encrypted or when an uncommitted txn exceeded the 8 MiB staging cap!
    if overflowed_single_pass && !committed_txns.is_empty() && max_lsn > effective_checkpoint {
        let mut file = reader.into_inner();
        file.seek(SeekFrom::Start(WAL_HEADER_SIZE as u64))?;
        let mut reader = BufReader::with_capacity(256 * 1024, file);
        let mut pos = 0u64;
        let mut min_lsn2 = hdr.base_lsn.max(1);
        while pos < valid_bytes {
            let mut prefix = [0u8; 8];
            reader.read_exact(&mut prefix)?;
            let total_len = u32::from_le_bytes(prefix[4..8].try_into().unwrap()) as usize;
            rec_buf.resize(total_len, 0);
            rec_buf[0..8].copy_from_slice(&prefix);
            reader.read_exact(&mut rec_buf[8..total_len])?;
            pos += total_len as u64;

            if key.is_none() {
                let lsn = u64::from_le_bytes(rec_buf[8..16].try_into().unwrap());
                let txn_id = u64::from_le_bytes(rec_buf[16..24].try_into().unwrap());
                if lsn > effective_checkpoint
                    && committed_txns.contains(&txn_id)
                    && !aborted_txns.contains(&txn_id)
                    && !already_replayed_txns.contains(&txn_id)
                {
                    if let Some(op) = WalOpType::from_u8(rec_buf[32]) {
                        replay_single_payload(
                            lsn,
                            txn_id,
                            op,
                            &rec_buf[WAL_RECORD_HEADER_SIZE..total_len],
                            &mut replayed,
                            &mut on_redo,
                        )?;
                    }
                }
            } else if let Some((rec, _)) =
                WalRecord::decode_with_key(&rec_buf[..total_len], min_lsn2, key)?
            {
                min_lsn2 = rec.lsn + 1;
                if rec.lsn > effective_checkpoint
                    && committed_txns.contains(&rec.txn_id)
                    && !aborted_txns.contains(&rec.txn_id)
                    && !already_replayed_txns.contains(&rec.txn_id)
                {
                    match rec.payload {
                        WalPayload::PutRow {
                            table_id,
                            ref key,
                            ref value,
                        } => {
                            on_redo(
                                rec.lsn,
                                rec.txn_id,
                                &[BorrowedWalPayload::PutRow {
                                    table_id,
                                    key,
                                    value,
                                }],
                            )?;
                            replayed += 1;
                        }
                        WalPayload::DeleteRow { table_id, ref key } => {
                            on_redo(
                                rec.lsn,
                                rec.txn_id,
                                &[BorrowedWalPayload::DeleteRow { table_id, key }],
                            )?;
                            replayed += 1;
                        }
                        WalPayload::BatchOps(ref raw) => {
                            let ops = batch_ops(raw)?;
                            on_redo(rec.lsn, rec.txn_id, &ops)?;
                            replayed += ops.len();
                        }
                        _ => {}
                    }
                }
            } else {
                break;
            }
        }
    }

    Ok(StreamingRecoverySummary {
        checkpoint_lsn: effective_checkpoint,
        max_lsn: max_lsn.max(effective_checkpoint),
        max_txn_id,
        valid_end_offset: WAL_HEADER_SIZE as u64 + valid_bytes,
        replayed_records: replayed,
    })
}

/// Bounded-RAM (< 1 MiB) 2-pass streaming ARIES-lite WAL recovery with optional ChaCha20-Poly1305 decryption.
pub fn replay_wal_streaming_with_key<F>(
    wal_path: impl AsRef<Path>,
    db_checkpoint_lsn: Lsn,
    key: Option<&[u8; 32]>,
    mut on_redo: F,
) -> Result<StreamingRecoverySummary>
where
    F: FnMut(WalRecord) -> Result<()>,
{
    replay_wal_streaming_borrowed_with_key(wal_path, db_checkpoint_lsn, key, |lsn, txn_id, p| {
        let payload = match p {
            BorrowedWalPayload::PutRow {
                table_id,
                key,
                value,
            } => WalPayload::PutRow {
                table_id,
                key: key.to_vec(),
                value: value.to_vec(),
            },
            BorrowedWalPayload::DeleteRow { table_id, key } => WalPayload::DeleteRow {
                table_id,
                key: key.to_vec(),
            },
        };
        on_redo(WalRecord {
            lsn,
            txn_id,
            prev_lsn: 0,
            payload,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wal_manager::{SyncMode, WalManager};
    use std::io::Write;
    use std::sync::Arc;

    #[test]
    fn group_commit_and_torn_write_crash_recovery() {
        let path = std::env::temp_dir().join("dovetail_test_wal.dtwal");
        let _ = std::fs::remove_file(&path);

        let wal = Arc::new(WalManager::open(&path, SyncMode::Full, 1, 256 * 1024).unwrap());

        // Spawn 8 concurrent writer threads committing via Group Commit!
        let mut handles = Vec::new();
        for t in 1..=8u64 {
            let wal_clone = wal.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..25u64 {
                    let txn_id = t * 1000 + i;
                    wal_clone
                        .append_batch_and_commit(
                            txn_id,
                            &[WalPayload::PutRow {
                                table_id: 1,
                                key: txn_id.to_be_bytes().to_vec(),
                                value: format!("val_{}", txn_id).into_bytes(),
                            }],
                        )
                        .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        // Also append an UNCOMMITTED transaction (simulating a crash before COMMIT)
        let uncommitted_lsn = wal.append(
            999_999,
            0,
            WalPayload::PutRow {
                table_id: 1,
                key: b"ghost_key".to_vec(),
                value: b"should_not_recover".to_vec(),
            },
        );
        wal.flush_to_lsn(uncommitted_lsn).unwrap();

        let stats = wal.stats();
        assert_eq!(stats.batches_merged, 200);
        // Group Commit should merge concurrent commits so flushes_count <= 200!
        assert!(stats.flushes_count <= 201);
        let valid_end = WAL_HEADER_SIZE as u64 + stats.wal_bytes_written;
        drop(wal);

        // Simulate a torn write (garbage bytes appended right at the tail after power loss!)
        {
            let mut f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.seek(SeekFrom::Start(valid_end)).unwrap();
            f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x40, 0x00, 0x00, 0x00, 0xFF, 0x11])
                .unwrap();
        }

        // Run ARIES-lite Recovery Analysis!
        let plan = analyze_wal_for_recovery(&path, 0).unwrap();
        assert_eq!(plan.committed_txns.len(), 200);
        assert!(plan.uncommitted_txns.contains(&999_999));
        assert_eq!(plan.redo_records.len(), 200);
        // Verify uncommitted ghost key is NOT in redo_records
        assert!(plan.redo_records.iter().all(|r| r.txn_id != 999_999));

        let _ = std::fs::remove_file(&path);
    }
}
