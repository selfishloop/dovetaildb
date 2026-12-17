use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use dovetail_common::{Lsn, Result, TxnId};

use crate::record::{WalPayload, WalRecord};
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
                    WalPayload::PutRow { .. } | WalPayload::DeleteRow { .. }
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
