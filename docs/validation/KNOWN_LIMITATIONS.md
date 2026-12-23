# DovetailDB — Known Limitations & Technical Risks

- **Engine Version:** `v0.2.0-beta.1` (Hardened Commit: `10c5937`)
- **Last Updated:** `2026-12-22`
- **Purpose:** Transparently document current architectural boundaries, unsupported semantics, testing caveats, and open risks ranked by severity.

---

## 0. Correctness Bugs Found 2026-12-22

**Linux cloud validation of `f245187` (GCP `n2-standard-4`, 2026-12-22): PASS.** It contains every fix listed below. Workspace tests 137/137, tests built with failpoints 107/107, durability 9/9, crash failpoints 9/9, 6,000 random `ALTER TABLE` scenarios, 0 wrong reads in 18 concurrent cases, 0 of 1,057 crash images bad. Raw data: [alter_table/linux_4v/](cloud/hardening_10c5937/alter_table/linux_4v/). Windows cloud: PASS on Azure `Standard_D4s_v5`: workspace tests 137/137, durability 9/9, crash failpoints 9/9, 2,000 random `ALTER TABLE` scenarios. The concurrent read checks and crash images ran on Linux only. Raw data: [beta2_f245187/](cloud/beta2_f245187/).

**Cost of the fixes, `10c5937` → `f245187` (same machine, medians of 5 rounds):** index reads next to writers 95.7k → 52.0k per second (−46%), the writes next to them 267k → 136k (−49%), writes next to full table scans 2,615 → 1,377 (−47%). Inside transactions, index reads next to writers −34%, writes −10%. Point reads and single-threaded writes changed by −6% to +1%. `10c5937` could return wrong rows in such workloads. The last four fixes changed nothing measurable against `e68fac2`.

**FIXED in `dfbee13` (local commit, 2026-12-22):** 0/60 bad repro iterations, 103/103 workspace tests, 9/9 failpoint and 9/9 durability scenarios on local Windows. Linux cloud: PASS (see the start of §0). **P0 — lost updates under buffer-pool eviction (affects `10c5937` and earlier).** When the working set exceeds the buffer pool and 2+ writers run concurrently, a page can be evicted and its frame reused between the evictor's `pin_count == 0` check and the page-table unmap. A late pinner then works on the wrong page. Acknowledged autocommit `UPDATE`s are silently lost (`integrity_check` still reports `ok`); one repro run also returned `Corruption("Unexpected EOF reading page ...")`. Present since `c4d0dec` (v0.1.0). Local Windows repro: `10c5937` lost updates in 44/60 iterations (86 updates), a scratch copy with the proposed fix in 0/60. Not seen with 1 writer or with data that fits the pool. Evidence: [eviction_race/](cloud/hardening_10c5937/eviction_race/) (`repro.rs`, `results.txt`, `proposed_fix.patch`).

**FIXED in `3ae77a6` (local commit, 2026-12-22) — stale reads and skipped pages during checkpoints.** With a small pool, readers active during a checkpoint could reload an outdated page, or move a dirty page so that the checkpoint skipped it before the WAL was reset. Local Windows repro: `dfbee13` 30/30 bad iterations (240 stale reads), fixed 0/30. Evidence: [checkpoint_race/](cloud/hardening_10c5937/checkpoint_race/). Linux cloud: PASS (see the start of §0).

**FIXED in `99c723d` (local commit, 2026-12-22) — WAL recovery could misplace rows.** `BTree::insert_batch` remembered the right leaf after a split even when the key went to the left leaf, so the next key could be stored in the wrong leaf and become unreachable by point lookup. A crash after interleaved concurrent inserts could therefore hide acknowledged rows. Also present in `10c5937`. Local Windows, 100 real process kills, each crash image recovered by both versions: `3ae77a6` 9/100 bad (9 acknowledged rows unreachable by id), `99c723d` 0/100. Simulated crashes: 55/300 vs 0/300. Evidence: [recovery_btree/](cloud/hardening_10c5937/recovery_btree/). Linux cloud: PASS (see the start of §0).

- `mid_group_commit_kill` catches this bug only intermittently, so earlier PASS results on older commits are not conclusive.
- The fix does not repair databases already recovered by an older version. `verify_integrity` reports the misplaced rows (`key violates parent lower bound`).

**FIXED in `ce79d1d` (local commit, 2026-12-22) — transactions starting during a checkpoint.** An explicit transaction could write while a checkpoint was flushing. After a crash, rolled-back values could reappear and acknowledged commits could be missing. Local Windows, side by side: `99c723d` 79/868 crash images bad (80 rolled-back values, 12 lost commits), `ce79d1d` 0/866. Evidence: [txn_checkpoint_race/](cloud/hardening_10c5937/txn_checkpoint_race/). Linux cloud: PASS (see the start of §0).

**FIXED in `e5e306b` (local commit, 2026-12-22) — `VACUUM` lost concurrent writes.** Rows committed by another connection while `VACUUM` ran were missing afterwards, without any error. Local Windows: `ce79d1d` 40/40 runs bad, fixed 0/100. With a transaction open, `VACUUM` also freed pages that the checkpoint on disk still referenced, so a crash could corrupt a table; fixed in the same commit. **All statements now wait while a full `VACUUM` runs.** Evidence: [ddl_vacuum_open/](cloud/hardening_10c5937/ddl_vacuum_open/). Linux cloud: PASS (see the start of §0).

**FIXED in `daaa21b` (local commit, 2026-12-22) — crash after DDL while a write transaction is open.** The database could not be opened after such a crash (`Unexpected EOF reading page`). Local Windows: `ce79d1d` 40/40 runs bad, fixed 0/100. Regression tests also cover indexes, views, `DROP`, new JSON keys and DDL inside its own transaction; triggers use the same code path but have no crash test. Evidence: [ddl_vacuum_open/](cloud/hardening_10c5937/ddl_vacuum_open/). Linux cloud: PASS (see the start of §0).

- `ALTER TABLE` and `TRUNCATE` now return an error while any transaction has uncommitted writes, including the caller's own. Before, they appeared to succeed without being durable.
- An index created since the last checkpoint is rebuilt from its table during crash recovery, so that recovery takes longer on large tables. Rebuild time: `NOT RUN`.
- A database that crashed before that checkpoint should not be opened with an older engine version, which does not know the rebuild marker.

**FIXED in `addb4cd` (local commit, 2026-12-22) — `CREATE INDEX` missed rows being changed.** Rows changed by an open transaction, or written by other connections during the build, were missing from the index, so queries using it silently returned incomplete results. Local Windows, writes during the build: 15/15 indexes incomplete before, 0/15 fixed (B-tree and full-text each). Regression tests compare every index type with a freshly built one. Indexes that are already incomplete are not repaired: drop and recreate them. **All statements now wait while `CREATE INDEX` runs.** Evidence: [index_open_txn/](cloud/hardening_10c5937/index_open_txn/). Linux cloud: PASS (see the start of §0).

**IMPROVED in `480f99c`, `011fc20`, `788610c`, `e5eafef` (local commits, 2026-12-23) — index reads.** Every row found through an index was looked up from the root of the tree, simple queries paid for the setup of complex ones, and reads next to writers locked all shards of the version store. Linux cloud (4 vCPU), `WHERE g = constant` with 10 matching rows, reads per second, medians of 5:

| Query | Writers | `1847f1b` | `e5eafef` | SQLite 3.45.1 |
|---|---|---:|---:|---:|
| Index has all columns, SQL text | none | 175,412 | 577,217 | 320,236 |
| Index has all columns, SQL text | 2 | 61,108 | 104,728 | 166,750 |
| Index has all columns, prepared | none | 209,359 | 995,699 | 1,134,128 |
| Index has all columns, prepared | 2 | 64,318 | 125,479 | 300,817 |
| Table needed, SQL text | none | 176,791 | 307,410 | 289,881 |
| Table needed, SQL text | 2 | 61,184 | 114,113 | 84,421 |
| Table needed, prepared | none | 206,479 | 408,393 | 628,226 |
| Table needed, prepared | 2 | 65,434 | 126,222 | 99,771 |

Still slower than SQLite: next to writers if the index has all columns (0.42× to 0.63×), and prepared queries without writers (0.65× to 0.88×). Next to writers, DovetailDB commits 3 to 6 times as many writes at the same time. The short path covers one equality condition without `ORDER BY` or `LIMIT`; other index queries only gain from reading rows in one pass. Full table scans without writers are 3% slower (3,361/s to 3,275/s). Checks on Linux at `e5eafef`: workspace tests 156/156, failpoint build 123/123, durability 9/9, crash 9/9, and 4,429,344 index reads next to 1,136,967 commits without an inconsistent result. Windows cloud: `NOT RUN`. Evidence: [index_reads_e5eafef/](cloud/index_reads_e5eafef/).

**FIXED in `1847f1b` (local commit, 2026-12-23) — writes waited for running table scans.** Every commit waited until the scans that were running had finished, so writes became slower the larger the table was. Linux cloud, 2 scanning and 2 writing connections, 20,000 rows, median of 5: 755 writes/s before, 187,004 after (SQLite 3.45.1: 56,970 to 70,023); with 200,000 rows 141 before, 202,820 after. Scans next to writers went from 1,651/s to 1,476/s, because the writers now use the CPU. 36,657 scans next to 24,756 commits and rollbacks all saw one point in time. Windows cloud: `NOT RUN`. Evidence: [scan_writes_1847f1b/](cloud/scan_writes_1847f1b/).

**FIXED in `c1774cb` (local commit, 2026-12-23) — P0: duplicates in `UNIQUE` columns and unique indexes. Affects `v0.2.0-beta.2`, probably every earlier version (`NOT RUN`).** Connections that inserted the same value at the same time could all succeed: 4 connections stored 1,128 rows for 300 distinct values. A value freed by an uncommitted `DELETE` or `UPDATE` could be taken by another connection, or missed by `CREATE UNIQUE INDEX`; after a rollback both rows had it (40/40 cases). `integrity_check` still reported `ok`. Local Windows after the fix: 0 duplicates, regression tests repeated 40/40, workspace tests 148/148. Linux cloud (GCP, at `1847f1b`, which includes this fix): workspace tests 152/152, regression tests 40/40, failpoint build 119/119, durability 9/9, crash 9/9. Windows cloud: `NOT RUN`.

- Existing duplicates are not repaired. `integrity_check` now names a pair of rows for each affected index; delete or change one of them. Creating the index again fails while there are duplicates; from reading the code, so does `VACUUM` (`NOT RUN`).
- A write that needs a value which another open transaction is changing now fails with a retryable conflict error, like a conflict on the same row.
- `CREATE UNIQUE INDEX` fails if rolling back an open transaction, including the caller's own, would bring a duplicate back. Commit first.
- `ROLLBACK TO SAVEPOINT` can fail if a unique index was created on the table after the savepoint. The whole transaction can still be rolled back.
- Cost, short local measurement (Windows, 1 connection, median of 5): in tables with a `UNIQUE` column, inserts are 13-15% slower, deletes 15% and updates of the unique column 21%. Updates of other columns are about 20% faster with any B-tree index.

**FIXED in `9924d5e` (local commit, 2026-12-22) — concurrent writers lost GIN and full-text index entries.** Two writers changing different rows could overwrite each other's shared index list. The rows stayed missing from index queries permanently, and `integrity_check` still reported `ok`. Local Windows, 4 writers and 400 rows: 10/10 runs lost rows before, for GIN and full-text; 0/10 after. The bug also exists in `ce79d1d`; earlier commits were not tested. Indexes that already lost entries are not repaired: drop and recreate them. Evidence: [index_concurrent_writes/](cloud/hardening_10c5937/index_concurrent_writes/). Linux cloud: PASS (see the start of §0).

**FIXED in `72a4893` (local commit, 2026-12-22) — index lookups missed older row versions.** A reader that had to see the previous value of a row (change not committed yet, or committed after the reader's transaction started) did not find the row through an index, and foreign key checks could miss child rows. All five index types now return the same rows as an unindexed query. Under concurrent writes, readers inside a transaction had 0 wrong results in every index case. Workspace tests 121/121, failpoints 9/9, durability 9/9 on local Windows. Evidence: [index_snapshot_reads/](cloud/hardening_10c5937/index_snapshot_reads/). Linux cloud: PASS (see the start of §0).

**FIXED in `30a02ca` (local commit, 2026-12-22) — P0: `ALTER TABLE` broke indexes, constraints and open transactions.** After `DROP COLUMN`, indexes on later columns pointed to the wrong column and queries silently missed rows. `RENAME COLUMN` left the old name in partial indexes, `CHECK` constraints and foreign keys, so later writes failed. `ADD COLUMN ... NOT NULL` without a default was accepted on a table with rows. Transactions that were already open could not read changed rows. All of this existed in `ac63aea` and probably in every earlier version (`NOT RUN`). Tables already damaged by `DROP COLUMN` are not repaired: drop and recreate their indexes; `integrity_check` now reports them. Evidence: [alter_table/](cloud/hardening_10c5937/alter_table/). Linux cloud: PASS (summary above).

- `DROP COLUMN` now also drops the indexes and `CHECK`/`UNIQUE` constraints that use the column, and fails if a foreign key of another table refers to it.
- `RENAME TO` fails while the table has triggers. Views and trigger bodies that mention a renamed or dropped column are not updated.
- A cursor that was opened before an `ALTER TABLE` returns an error at its next read from the table.

**FIXED in `21d4db6` (local commit, 2026-12-22) — a rename could be undone by reopening.** If a rename directly followed another schema change or checkpoint, it was not written to disk. The old table or column name came back when the database was opened again. Also present in `ac63aea`. Evidence: [alter_table/](cloud/hardening_10c5937/alter_table/). Linux cloud: PASS (summary above).

**FIXED in `ff9fb0b` (local commit, 2026-12-22) — an index on a JSON path did not find numbers and booleans.** An old database file with such an index: 4 of 5 queries found 0 rows instead of 300 or 600; opened with the new version, all 5 are right, because these indexes are rebuilt when the file is opened (the time this takes on large tables is `NOT RUN`). Older engine versions cannot read an index in the new format. Evidence: [alter_table/](cloud/hardening_10c5937/alter_table/). Linux cloud: PASS (summary above).

**FIXED in `f245187` (local commit, 2026-12-22) — `integrity_check` reported `ok` for wrong indexes.** It never looked into GIN and full-text indexes and compared only the number of entries of the others. It now compares every entry of every index with the table. Earlier `integrity_check = ok` results therefore say nothing about index contents. Evidence: [alter_table/](cloud/hardening_10c5937/alter_table/). Linux cloud: PASS (summary above).

- All statements wait while the full check runs. Its duration on large databases is `NOT RUN`. `quick_check` does not compare index contents.
- GIN and full-text indexes are skipped, without a message, while a transaction has uncommitted writes. The ranking statistics of full-text indexes are not checked. Temporary tables are not checked.

**FIXED in `e68fac2` (local commit, 2026-12-22) — index queries were slow when old row versions piled up.** B-tree / GIN / full-text queries per second on local Windows (medians of 4 runs): 100 old versions 18.0k / 9.0k / 7.7k → 73.9k / 50.7k / 62.8k; 10,000 old versions 212 / 105 / 90 → 58.9k / 41.3k / 41.4k. Writes and queries without old versions show no clear change; index reads with 4 threads measured 7% lower, within the variation seen between runs. Remaining cost: the first query on an index after many changes reads all new old versions once (B-tree / GIN / full-text: 5 / 10 / 24 ms for 10,000, 72 / 199 / 393 ms for 100,000), and other queries on that index wait for it. The keys use extra memory until the old versions are gone; `version_store_bytes` does not include them and their size was not measured (`NOT RUN`). Workspace tests 128/128, failpoints 9/9, durability 9/9. Evidence: [index_old_versions/](cloud/hardening_10c5937/index_old_versions/). Linux cloud: PASS (see the start of §0).

**FIXED in `72eeefc` (local commit, 2026-12-22) — queries without an index returned wrong rows during concurrent rollbacks.** Before, 1,081 of 35,879 reads outside a transaction and 150 of 21,076 inside one were wrong; now 0 of 23,926 and 0 of 15,447. Star joins, JSON scans and foreign key checks without an index did not look for older row versions at all; fixed too. Evidence: [scan_snapshot_reads/](cloud/hardening_10c5937/scan_snapshot_reads/). Linux cloud: PASS (see the start of §0).

**FIXED in `ac63aea` (local commit, 2026-12-22) — reads outside a transaction could rarely miss a row during concurrent writes.** Before, up to 33 of 39,900 reads were wrong; now 0 in all 18 cases. Workspace tests 125/125, failpoints 9/9, durability 9/9 on local Windows. Median cost (6 runs in alternating order): index queries 4–9% slower, single-threaded updates 4%, table scans no clear loss. Evidence: [scan_snapshot_reads/](cloud/hardening_10c5937/scan_snapshot_reads/). Linux cloud: PASS (see the start of §0).

**Known cost of `ac63aea` — deletes next to reads leave markers until `VACUUM`.** A delete outside a transaction that runs at the same time as a read now marks the row as deleted instead of removing it. This already happened while a transaction was open. Workloads with many deletes and constant reads need `VACUUM` to get the space back. Size and speed effect: `NOT RUN`.

---

## 1. Transaction Isolation Semantics (Snapshot Isolation, NOT Serializable)

- **What DovetailDB Provides:** Multi-Version Concurrency Control (MVCC) **Snapshot Isolation** with per-row exclusive write locks and **First-Committer-Wins** conflict detection (SQLSTATE `40001`). This matches PostgreSQL's `REPEATABLE READ` isolation level.
- **What DovetailDB Does NOT Provide:** **Serializable Snapshot Isolation (SSI)** / predicate locking.
- **Verified Behavior:** Our explicit write-skew probe (`snapshot_isolation_write_skew_probe` in §3) confirms that two concurrent transactions reading overlapping sets and updating disjoint rows (`id=1` vs `id=2`) can both commit (`write_skew_observed: true`). Applications requiring true `SERIALIZABLE` invariants across disjoint rows must use application-level coordination or serialize via a shared row lock (`UPDATE` on a guard row).

---

## 2. `TIMESTAMP` / `TIMESTAMPTZ` Sub-Second Precision

- **Storage Representation:** `DataType::Timestamp` and `DataType::TimestampTz` are stored internally as whole Unix epoch **seconds** (`i64`).
- **Behavior:** Fractional seconds supplied in SQL literals or binary PG Wire parameters (e.g., `'2026-06-15 14:30:45.123456'`) are parsed without error and **truncated to whole-second precision** (`2026-06-15 14:30:45`). Invalid dates/times (e.g. `'2026-02-30'`, `'not-a-timestamp'`) return explicit errors (`22007` / `InvalidArgument`) rather than silently coercing to epoch `0`.
- **C-ABI Contract (`include/dovetail.h`):** `dt_column_type()` returns `DT_TYPE_INT64`; `dt_column_int64()` returns Unix epoch seconds (`i64`); `dt_column_text()` returns formatted ISO-8601 (`YYYY-MM-DD HH:MM:SS` / `YYYY-MM-DD HH:MM:SS+00`).
- **Implication:** Workloads requiring microsecond/nanosecond timestamp uniqueness or ordering should store epoch microseconds in `BIGINT` until microsecond native timestamps are introduced in a future disk-format revision.

---

## 3. Crash Testing Caveats (Process Kill / VM Reset vs Physical Power Loss)

- **Tested & Verified:**
  - Real OS abrupt process kills (`SIGKILL` on Linux, `TerminateProcess` on Windows) across pre-commit, post-commit, mid-checkpoint, and mid-group-commit windows.
  - 9 deterministic storage/WAL/B+Tree/DWB/VACUUM/recovery failpoints (`--features failpoints`).
  - 3 consecutive real **GCP Compute Engine VM Hard Resets** (`gcloud compute instances reset`) with externally-persisted commit acknowledgements (`1,407 / 1,407` commits recovered, `0` lost).
  - Isolated `tmpfs` `ENOSPC` disk-full injection & recovery on Linux.
- **What Is NOT Simulated:** Physical server power loss with **volatile NVMe/SSD controller write-cache loss** (drives that lie about `fsync`/`FlushFileBuffers` FUA barriers) or silent storage-controller firmware corruption. DovetailDB relies on OS `fsync`/`FlushFileBuffers` durability guarantees plus CRC32C page checksums and `.dtdwb` doublewrite torn-page protection.

---

## 4. Single-Process Embedded RW Lock Model

- **Embedded Mode:** DovetailDB acquires an exclusive OS advisory/mandatory file lock (`<db>.lock`) for read-write handles. A second independent read-write OS process opening the same `.dtdb` file is cleanly rejected (`DatabaseLocked`). Multiple concurrent read-only processes (`read_only: true`) are supported safely.
- **Multi-Process Concurrent Writers:** Supported via the standalone **`dovetail-pgwire` server** (TCP loopback or Linux Unix Domain Socket `--unix-socket`), which multiplexes hundreds of external client processes over a single shared engine instance.

---

## 5. Checkpoint Latency Under Heavy Dirty Buffers

- **Trade-Off Made for 100% Crash Consistency (Commit `85d2663`):** Because DovetailDB uses a logical row-level WAL (`PutRow`/`DeleteRow`) rather than physical page-level ARIES redo/undo logging, `.dtdb` on disk must transition atomically between structurally consistent B+Tree snapshots.
- **Impact:** Removing fuzzy Phase-1 pre-flushes and spilling evicted dirty pages to `.dtspill` eliminated two real P0 crash-corruption bugs (stale `page_count` on mid-checkpoint kill and zero-hole child pages on small-pool dirty eviction), at the cost of holding `checkpoint_gate.write()` for the duration of a dirty checkpoint flush (typically `~17–40 ms` for 100K-row dirty batches on Linux, `~100–600 ms` for 37–60 MiB dirty flushes). Clean checkpoints remain O(1) zero-fsync (`~0.02 ms`).
- **Measured cost vs `53cefed` (Linux 4v, 4 alternating rounds, median worst writer stall):** 100K rows `7–12 ms → 15–29 ms`; 1M rows `12–121 ms → 32–242 ms`; 10M rows with 1% spread dirty rows `184 ms → 3,151 ms` (max `3,174 ms`). Earlier Phase A runs saw up to `~4.9 s`. Raw data: [linux_4v_recheck/dckpt/](cloud/hardening_10c5937/linux_4v_recheck/dckpt/).
- **Checkpoint starvation:** checkpoints are skipped (and `checkpoint()` still returns `Ok`) while any explicit write transaction is open. With 4 overlapping explicit writers the WAL grew `~7 MiB/s` past a 1 MiB threshold and was only recycled once writers stopped. `53cefed` behaves the same way.

---

## 6. High-Cardinality `GROUP BY` Spill-to-Disk

- The executor currently performs in-memory hash aggregation (`FxHashMap`) without external disk spill for `GROUP BY`. Memory usage scales linearly with distinct group count (`~128–210 B/group` depending on key type); bounded memory limits are tracked in [GROUP_BY_SCALING.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/GROUP_BY_SCALING.md).

---

## 7. Known Performance Gaps vs Reference Engines (Honest Accounting)

| Area | DovetailDB | Reference Engine | Root Cause |
|---|---:|---:|---|
| **Uncompressed Disk Size** | `~1.3×–2.5×` | SQLite 3.49.1 (`1.0×`) | `16 KiB` pages + fixed 16B MVCC header (`xmin`/`xmax`) vs SQLite `4 KiB` pages + varints |
| **Writes next to full table scans (Linux 4v)** | `1,386/s` | SQLite 3.45.1 (`58,099/s`, `0.02×`) | `v0.2.0-beta.2` only. Fixed in `1847f1b`: `187,004/s`, see §0 |
| **Index reads inside the application (Linux 4v)** | `203K/s`, next to writers `54K/s` | SQLite 3.45.1 (`338K/s` and `165K/s`) | `v0.2.0-beta.2` only. Improved up to `e5eafef`: `577K/s`, next to writers `105K/s`, see §0 |
| **32c Durable Write** | `25,018 TPS` Linux, `4,830 TPS` Windows | PostgreSQL 18 (`35,989`, `0.70×`; `8,892`, `0.54×`) | Single WAL group-commit leader vs PG multi-slot WAL insertion |
| **Mixed 70/30, 32 connections (Windows)** | `15,693/s` | PostgreSQL 18 (`30,712/s`, `0.51×`; Linux `1.19×`) | Not investigated |
| **Replay of 100K rows from the WAL** | `18.2 ms` Linux, `30.3 ms` Windows | SQLite (`3.4 ms`, `14.6 ms`) | Not investigated |
| **Update/Delete churn + `VACUUM`** | `310.2 ms` Linux, `558.2 ms` Windows | SQLite (`185.8 ms`, `351.0 ms`) | Not investigated |
| **100K Result Streaming (Linux 4v)** | `2.46M rows/s` | PostgreSQL 18 (`2.90M rows/s`, `0.85×`) | Row encoding & TCP socket copy overhead (`0.98×` on Windows) |
| **Server memory (Linux 4v)** | `104–116 MiB` PSS | PostgreSQL 18 (`73–215 MiB`) | More than PG in 11 of 15 scenarios |
| **50K JSONB load + filter (Windows)** | `65.3 ms` | SQLite (`49.5 ms`, `0.76×`; Linux `1.09×`) | Not investigated |

Range scans and 3-table joins, which were slower than PostgreSQL at `1558138`, are now 1.1× and 2.5× as fast as PostgreSQL on Linux. The insert of 1M rows takes 28% longer than at `1558138` on Linux and 10% longer on Windows (not investigated). All results: [BETA2_COMPARISON.md](BETA2_COMPARISON.md).

---

## 8. Items Not Yet Executed (Held for User Approval or Cloud Quota)

1. **§10 8-Hour Parallel Overnight Soak (Linux + Windows):** `NOT RUN` — awaiting explicit user approval.
2. **§10 24-Hour & 48-Hour Endurance Soaks:** `NOT RUN` — held pending separate approval.
3. **§9 Expanded 4v/8v CPU & Allocator Scaling on `10c5937`:** `NOT RUN` — awaiting explicit user approval (prior `1558138` 4v/8v baseline exists).
4. **16 vCPU / 32 vCPU Linux & 8/16/32 vCPU Windows:** `ENVIRONMENT BLOCKED (trial quota)` — free-trial vCPU limits.
5. **Windows Isolated `ENOSPC` Disk-Full Test:** `NOT RUN` on Windows (tested & verified PASS on Linux isolated 8 MiB `tmpfs`; Windows lacked an isolated virtual loopback volume without modifying host disk configuration).
