mod cold_versions;
pub mod lock_manager;
pub mod snapshot;
mod status_table;
pub mod version_store;

pub use lock_manager::RowLockManager;
pub use snapshot::{ReadSnapshot, Snapshot, Timestamp, TxnManager, TxnStatus, VisibilityGuard};
pub use version_store::{IndexChange, OldRows, OldVersion, VersionPositions, VersionStore};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_isolation_visibility_and_gc() {
        let tm = TxnManager::new(1);
        let vs = VersionStore::new();

        // T1 inserts row v1 and commits
        let s1 = tm.begin();
        let v1_bytes = {
            let mut b = vec![0u8; 24];
            b[0..8].copy_from_slice(&s1.txn_id.to_le_bytes());
            b[16..24].copy_from_slice(&100i64.to_le_bytes());
            b
        };
        tm.commit(s1.txn_id);

        // Reader R1 starts snapshot BEFORE T2 updates the row!
        let r1 = tm.begin();
        assert!(tm.is_visible(s1.txn_id, 0, &r1));

        // T2 updates row to v2 (pushes v1 to VersionStore with xmax = T2)
        let s2 = tm.begin();
        vs.push_old_version(1, b"k1", s1.txn_id, s2.txn_id, v1_bytes.clone());

        // While T2 is uncommitted:
        // - R1 cannot see T2's new version, and MUST see v1 from VersionStore!
        assert!(!tm.is_visible(s2.txn_id, 0, &r1));
        assert_eq!(vs.find_visible(1, b"k1", &r1, &tm).unwrap().unwrap()[16..24], 100i64.to_le_bytes());
        // - T2 sees its own new version, NOT v1!
        assert!(tm.is_visible(s2.txn_id, 0, &s2));
        assert!(vs.find_visible(1, b"k1", &s2, &tm).unwrap().is_none());

        // T2 commits!
        tm.commit(s2.txn_id);

        // R1 (started before T2 committed) STILL sees v1 (Repeatable Read / Snapshot Isolation!)
        assert!(!tm.is_visible(s2.txn_id, 0, &r1));
        assert!(vs.find_visible(1, b"k1", &r1, &tm).unwrap().is_some());

        // New reader R2 sees T2's committed v2!
        let r2 = tm.begin();
        assert!(tm.is_visible(s2.txn_id, 0, &r2));
        assert!(vs.find_visible(1, b"k1", &r2, &tm).unwrap().is_none());

        // GC cannot reclaim v1 while R1 is still active
        assert_eq!(vs.gc(tm.oldest_needed_ts(), &tm), 0);

        // Once R1 ends, GC reclaims v1 cleanly!
        tm.commit(r1.txn_id);
        tm.commit(r2.txn_id);
        let reclaimed = vs.gc(tm.oldest_needed_ts(), &tm);
        assert_eq!(reclaimed, 1);
    }

    #[test]
    fn txn_statuses_pruned_and_bounded() {
        let tm = TxnManager::new(1);
        let aborted = tm.begin();
        tm.abort(aborted.txn_id);

        // Hold an active snapshot while 60,000 autocommit writes execute
        let reader = tm.begin();
        let (first_after_reader, _) = tm.commit_autocommit();
        for _ in 0..60_000 {
            tm.commit_autocommit();
        }
        // Reader must STILL NOT see writes committed after its read_ts
        assert!(!tm.is_visible(first_after_reader, 0, &reader));
        // Aborted txn must STILL be remembered as Aborted
        assert_eq!(tm.status_of(aborted.txn_id), TxnStatus::Aborted);

        // Once reader ends, pruning reclaims old committed statuses and bounds table size
        tm.commit(reader.txn_id);
        let pruned = tm.prune_committed();
        assert!(pruned > 40_000, "expected >40k pruned, got {}", pruned);
        assert!(
            tm.status_table_len() <= 20_000,
            "expected bounded status table, got {}",
            tm.status_table_len()
        );
        // Aborted txn is STILL preserved, and old committed txns remain visible as committed
        assert_eq!(tm.status_of(aborted.txn_id), TxnStatus::Aborted);
        let fresh_snap = tm.read_only_snapshot();
        assert!(tm.is_visible(first_after_reader, 0, &fresh_snap));
    }

    /// Regression: a commit waited until a running scan had released its visibility guard.
    #[test]
    fn commits_do_not_wait_for_scans() {
        let tm = TxnManager::new(1);
        let old = tm.begin();
        let snapshot = tm.read_snapshot();
        let scan = tm.visibility_guard();
        std::thread::scope(|s| {
            s.spawn(|| {
                tm.commit(old.txn_id);
                for _ in 0..100_000 {
                    tm.commit_autocommit();
                }
            });
        });
        assert!(!scan.is_visible(old.txn_id, 0, &snapshot));
        let newest = tm.next_txn_id_hint() - 1;
        assert!(!scan.is_visible(newest, 0, &snapshot));
        assert!(scan.is_visible(newest, 0, &tm.read_only_snapshot()));
    }

    /// Every snapshot sees all transactions up to its `read_ts` and none after it.
    #[test]
    fn snapshots_are_consistent_while_others_commit() {
        let tm = TxnManager::new(1);
        // The newest transaction that has ended; 0 in the end.
        let ended = std::sync::atomic::AtomicU64::new(tm.commit_autocommit().0);
        let order = std::sync::atomic::Ordering::SeqCst;
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| loop {
                    let vis = tm.visibility_guard();
                    let ended_before = ended.load(order);
                    let snapshot = tm.read_snapshot();
                    for _ in 0..3 {
                        let now = ended.load(order);
                        if now == 0 || ended_before == 0 {
                            return;
                        }
                        for id in ended_before.saturating_sub(300).max(1)..=now {
                            let visible = vis.is_visible(id, 0, &snapshot);
                            assert!(visible || id > ended_before, "{id} is missing");
                            assert_eq!(visible, tm.is_visible(id, 0, &snapshot));
                            assert_eq!(visible, vis.commit_ts_of(id).unwrap() <= snapshot.read_ts);
                        }
                    }
                });
            }
            for i in 0..200_000 {
                let id = if i % 3 == 0 {
                    let txn = tm.begin();
                    tm.commit(txn.txn_id);
                    txn.txn_id
                } else {
                    tm.commit_autocommit().0
                };
                ended.store(id, order);
            }
            ended.store(0, order);
        });
    }
}
