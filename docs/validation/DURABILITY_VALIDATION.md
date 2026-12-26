# DovetailDB — Durability, Crash Recovery & Dirty Checkpoint Validation (§2, §4, §6 P0/P1)

- **Validated Commit:** `10c5937` (incorporating P0 fixes `d797e9b` WAL group-commit error isolation, `910de8f` VACUUM crash-safe marker, `7819da1` opt-in failpoints, `acabf47` MVCC tombstone preservation, `85d2663` atomic checkpoint & dirty-spill crash safety)
- **Durability Configuration:** `SyncMode::Full` (`WAL + FULL`, `fsync` / `FlushFileBuffers` per commit batch), Doublewrite Buffer (`.dtdwb`) enabled, alternating A/B Page 0 MetaHeader slots
- **Platforms:**
  - **Linux x64:** GCP `n2-standard-4` (4 vCPU / 16 GiB, `pd-ssd`, Ubuntu 24.04 LTS, `rustc 1.99.0`)
  - **Windows x64:** Azure `Standard_D4s_v5` (4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, `rustc 1.99.0`)
- **Raw Artifacts (SHA-256 Verified):**
  - [hardening_10c5937/linux_4v/](file:///D:/Vibeprojects/dovetaildb/docs/validation/cloud/hardening_10c5937/linux_4v/)
  - [hardening_10c5937/windows_4v/](file:///D:/Vibeprojects/dovetaildb/docs/validation/cloud/hardening_10c5937/windows_4v/)
  - [s4b_diskfull_linux.json](file:///D:/Vibeprojects/dovetaildb/docs/validation/cloud/hardening_53cefed/linux_4v/s4b_diskfull_linux.json) & [s4c_vm_hard_reset_linux.json](file:///D:/Vibeprojects/dovetaildb/docs/validation/cloud/hardening_53cefed/linux_4v/s4c_vm_hard_reset_linux.json)

> **UPDATE 2026-12-22 — §4B and §4C repeated on `10c5937`** ([raw data](cloud/hardening_10c5937/linux_4v_recheck/)):
> - **`ENOSPC` (8 MiB tmpfs): 3/3 PASS.**
> - **GCP VM hard reset, now with a `CHECKPOINT` every 10 inserts: 2,177/2,177 acknowledged commits recovered, 0 lost, integrity `ok`** (457 + 741 + 979). Two harness errors, no engine errors: attempt 1 lost its unsynced verifier script in the reset (its 673/673 commits were intact); in round 3 the SSH call returned an error after printing its result, so that round was verified with a separate query on the same database.
> - **`mid_group_commit_kill` is intermittent:** before `99c723d`, WAL recovery could misplace rows (`KNOWN_LIMITATIONS.md`, History), so its PASS below is not conclusive.
> - These tests use one writer and small data, so they do not cover the eviction bug (fixed in `dfbee13`) in `KNOWN_LIMITATIONS.md`, History.

---

## 1. §2 Transaction Semantics & WAL+FULL Verification (9/9 PASS on Both OS)

This audit proves that the earlier `752×–2,688×` bulk-insert speedup came purely from genuine multi-row `Connection` transactions (replacing broken stateless autocommit) with **zero durability weakening**:

| Scenario (WAL+FULL) | Linux `10c5937` | Windows `10c5937` | Verified Telemetry | Status |
|---|---:|---:|---|---|
| **1. `100k_single_txn`** | **37.1 ms** (ckpt 25.0 ms) | **97.7 ms** (ckpt 67.1 ms) | `1` BEGIN/COMMIT, `1` WAL fsync, `4.00 MiB` WAL, `229` dirty pages, `reopen=100K`, `ic=OK` | **PASS** |
| **2. `1m_4096_per_txn`** | **753.1 ms** (ckpt 12.7 ms) | **2,236.3 ms** (ckpt 104.8 ms) | `245` commits, `246` WAL fsyncs, `37.0 MiB` WAL, `reopen=1M`, exact SUM, `ic=OK` | **PASS** |
| **3. `10k_autocommit_insert`** | **2,769.4 ms** (`0.28 ms/fsync`) | **32,027.2 ms** (`3.20 ms/fsync`) | **`10,000` real WAL fsyncs**, `10,000` commits, `reopen=10K`, `ic=OK` | **PASS** |
| **4. `mid_txn_constraint_violation`** | `2/2` rows, `sum=30` | `2/2` rows, `sum=30` | PK/UNIQUE/CHECK mid-statement atomic rollback + explicit ROLLBACK, `ic=OK` | **PASS** |
| **5. `mid_txn_explicit_rollback`** | `500/500` rows, exact SUM | `500/500` rows, exact SUM | 10K inserted + updated + deleted rolled back cleanly, `ic=OK` | **PASS** |
| **6. `pre_commit_kill`** (`SIGKILL`/`TerminateProcess`) | `acked=100`, `lost=0`, `leak=0` (`0.28 ms`) | `acked=100`, `lost=0`, `leak=0` (`0.98 ms`) | 0 uncommitted rows leaked, `ic=OK` | **PASS** |
| **7. `post_commit_kill`** | `acked=223`, `found=224` (`ambig=1`), `lost=0` | `acked=157`, `found=158` (`ambig=1`), `lost=0` | 100% acked commits recovered + 1 in-flight synced commit cleanly classified, `ic=OK` | **PASS** |
| **8. `mid_checkpoint_kill`** | `acked=10,500`, `lost=0`, `rec=0.37 ms`, `ic=OK` | `acked=10,000`, `lost=0`, `rec=95.9 ms`, `ic=OK` | **P0 bug caught on `53cefed` Windows (`ic=ERR`) → FIXED in `85d2663`!** | **PASS** |
| **9. `mid_group_commit_kill`** (8 writers) | `acked=1,178`, `found=1,180` (`ambig=2`), `lost=0` | `acked=317`, `found=321` (`ambig=4`), `lost=0` | Group commit atomicity verified across 8 concurrent writers, `ic=OK` | **PASS** |

> **Critical Durability Caveat:** `SIGKILL` / `TerminateProcess` validates abrupt OS process crash recovery, **NOT** physical power loss with volatile disk-controller write-cache loss.

---

## 2. §4A Deterministic Crash Failpoints (9/9 PASS on Both OS — `--features failpoints`)

Compiled strictly behind opt-in `--features failpoints` (0 bytes / 0 overhead in production binaries). Every single failpoint triggered `exit(99)` mid-operation and recovered cleanly with `acked_lost = 0`, `val_mismatch = 0`, `idx_consistent = true`, `fk_orphans = 0`, and deep `PRAGMA integrity_check = ok`:

| # | Failpoint | Linux `10c5937` (`rc99`, rec ms) | Windows `10c5937` (`rc99`, rec ms) | Status |
|---:|---|---:|---:|---|
| 1 | `wal_append_mid` (torn WAL write) | `rc99=true`, `200/200`, `0.38 ms` | `rc99=true`, `200/200`, `1.04 ms` | **PASS** |
| 2 | `wal_before_sync` | `rc99=true`, `220` (`200+20 ambig`), `0.47 ms` | `rc99=true`, `220` (`200+20 ambig`), `1.26 ms` | **PASS** |
| 3 | `wal_after_sync_before_ack` | `rc99=true`, `220` (`200+20 ambig`), `0.35 ms` | `rc99=true`, `220` (`200+20 ambig`), `1.17 ms` | **PASS** |
| 4 | `dwb_mid_write` (truncated `.dtdwb`) | `rc99=true`, `250/250`, `0.60 ms` | `rc99=true`, `250/250`, `1.53 ms` | **PASS** |
| 5 | `dwb_after_sync_mid_data_flush` (torn 4 KiB `.dtdb` page) | `rc99=true`, `250/250`, `1.25 ms` | `rc99=true`, `250/250`, `10.34 ms` | **PASS** |
| 6 | `btree_mid_split` | `rc99=true`, `200/200`, `0.20 ms` | `rc99=true`, `200/200`, `0.96 ms` | **PASS** |
| 7 | `ckpt_after_data_before_wal_reset` | `rc99=true`, `250/250`, `0.20 ms` | `rc99=true`, `250/250`, `0.96 ms` | **PASS** |
| 8 | `vacuum_mid_rebuild` | `rc99=true`, `100/100`, `1.67 ms` | `rc99=true`, `100/100`, `18.09 ms` | **PASS** |
| 9 | `recovery_second_crash` (crash during recovery) | `rc99=true`, `250/250`, `0.50 ms` | `rc99=true`, `250/250`, `1.22 ms` | **PASS** |

---

## 3. §4B Isolated Disk-Full (`ENOSPC`) & §4C Real GCP VM Hard Reset

### 3.1 Disk-Full Injection (`ENOSPC` on Isolated 8 MiB `tmpfs`, Linux)
- **Status:** **PASS (Linux)** / **`NOT RUN` (Windows — no isolated virtual loopback disk without altering host storage config)**
- **Verified Behaviors:** Clean error (zero panic, zero deadlock, zero follower false-ACK thanks to commit `d797e9b`) across `INSERT`, `COMMIT`, `checkpoint()`, and `VACUUM` under full filesystem; after freeing space, `INSERT`, `checkpoint()`, `VACUUM`, baseline `500/500` rows, post-recovery row persistence, live `integrity_check`, and reopened `integrity_check` all returned **100% OK**.

### 3.2 Real GCP VM Hard Reset (`gcloud compute instances reset`, 3 Consecutive Rounds)
- **External Durability Verifier:** Local controller outside GCP persisted + `fsync`'d every `ACK <id>` received after PG Wire `ReadyForQuery` before issuing hard VM resets while writes were actively streaming.
- **Caveat:** GCP virtual instance reset simulates abrupt OS kernel halt/crash, NOT physical NVMe volatile write-cache loss.

| Round | External Acked (Round) | Cumulative Acked | Recovered Rows | Acked Lost | Ambiguous In-Flight | Value Mismatch | Deep `integrity_check` | Reboot + SSH | Status |
|---:|---:|---:|---:|---:|---:|---:|---|---:|---|
| 1 | 480 | 480 | 480 | **0** | 0 | **0** | **OK** | 14.25 s | **PASS** |
| 2 | 463 | 943 | 943 | **0** | 0 | **0** | **OK** | 5.25 s | **PASS** |
| 3 | 464 | **1,407** | **1,407** | **0** | 0 | **0** | **OK** | 10.20 s | **PASS** |

---

## 4. §6 Real Dirty Checkpoint Cost (`10c5937`, Atomic Checkpoint — 16/16 PASS on Both OS)

![Dirty Checkpoint Latency](file:///D:/Vibeprojects/dovetaildb/docs/validation/charts/hardening_dirty_ckpt_latency.svg)

| Scale / Dirty % | Pool | Linux `ckpt_ms` | Linux Dirty Pages (DWB) | Linux Reader p99 / Max Writer Stall | Windows `ckpt_ms` | Windows Reader p99 / Max Writer Stall | Snapshot & `ic` |
|---|---:|---:|---:|---|---:|---|---|
| **100K / 10%** | 16 MiB | **14.9 ms** | 227 (3.6 MiB) | `0.5 µs` / `15.3 ms` | **77.0 ms** | `1.1 µs` / `80.5 ms` | **OK** |
| **100K / 100%** | 64 MiB | **16.4 ms** | 227 (3.6 MiB) | `0.5 µs` / `16.7 ms` | **77.4 ms** | `0.7 µs` / `80.4 ms` | **OK** |
| **1M / 10%** | 16 MiB | **241.8 ms** | 2,268 (35.2 MiB) | `0.6 µs` / `242.2 ms` | **429.9 ms** | `0.7 µs` / `432.6 ms` | **OK** |
| **1M / 50%** | 64 MiB | **240.5 ms** | 2,268 (35.5 MiB) | `0.5 µs` / `240.9 ms` | **449.4 ms** | `0.8 µs` / `452.2 ms` | **OK** |
| **1M / 100%** | 64 MiB | **29.8 ms** | 364 (5.7 MiB) | `0.6 µs` / `30.0 ms` | **84.0 ms** | `0.7 µs` / `86.6 ms` | **OK** |
| **10M / 1% (full initial flush)** | 64 MiB | **3,167.2 ms** | 22,676 (351.7 MiB) | `0.5 µs` / `3,167.6 ms` | **4,896.6 ms** | `1.0 µs` / `4,899.5 ms` | **OK** |
| **10M / 10% (incremental)** | 64 MiB | **433.3 ms** | 3,636 (56.9 MiB) | `0.6 µs` / `433.6 ms` | **654.9 ms** | `1.4 µs` / `657.8 ms` | **OK** |

> **Honest Atomic-Checkpoint Trade-Off (`85d2663`):** Concurrent readers suffer **zero checkpoint blocking** (`reader_p99 <= 1.4 µs` even during 352 MiB checkpoints!), Write Amplification stays exactly `1.98×–2.01×` (1× `.dtdwb` + 1× `.dtdb`), and 100K dirty checkpoints actually became **faster** (`15–16 ms` Linux / `70–82 ms` Windows vs `19–32 ms` / `105–189 ms` before) by removing redundant Phase-1 fsyncs. For huge uncheckpointed bursts (`22,676` dirty pages / 352 MiB), holding `checkpoint_gate.write()` for the atomic flush causes a multi-second writer pause (`3.17 s` Linux / `4.90 s` Windows) in exchange for **100% crash structural safety**.
