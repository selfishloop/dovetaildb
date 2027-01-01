# DovetailDB — Known Limitations

- **Version:** `v0.2.0-beta.4`, engine code of `ceb6c1c` with the fix `19d0194`
- **Last updated:** 2026-12-30

Machines: Linux on Google `n2-standard-4`, Windows on Azure `Standard_D4s_v5`, 4 vCPUs each. All measurements are in [BETA4_COMPARISON.md](BETA4_COMPARISON.md).

## 1. SQL

- **Not supported:** stored functions and PL/pgSQL, roles and `GRANT`, row-level security, range types, `CREATE DOMAIN`, composite types, `CITEXT`, GIN indexes on arrays and `PARTITION BY` for tables. They give an error. `pg_dump` does not work.
- **Differences from PostgreSQL 18:** 422 statements of our suite give another answer, about 300 of them because of range types and the `to_reg...` functions. The list is [known_failures.txt](../../crates/dovetail-pgwire/tests/sql/known_failures.txt). [SQL_CORE.md](../SQL_CORE.md) explains the intended differences.
- **Indexes on one column and `NULL`:** `ORDER BY ... LIMIT` finds rows with `NULL` by the index, but reads the table if there is a second sort key and `NULL` is frequent, and for indexes of older files until `REINDEX`.
- **Queries inside each other:** at most 1,500, and joins or `NESTED` paths inside each other at most about 750. Very deep statements are slow to plan: 1,400 subqueries inside each other take about 10 seconds. A query of a `WITH` clause that refers to the outer query and is used twice still doubles the work with every level.
- **Full-text search** knows English, Turkish and `simple`. `@@` does not use an index `USING FTS`.

## 2. Transactions

- `SERIALIZABLE` looks at whole tables, so it gives up with `40001` more often than PostgreSQL.
- `FOR SHARE` locks a row for one transaction only.
- In a program with the database inside, a statement waits at most 5 seconds for a lock unless `lock_timeout` or the option `lock_wait` says otherwise. The server waits without a limit, as PostgreSQL does.
- The Rust `Connection` API lets a transaction go on after an error. The server and the bindings for C, C#, Python and Node.js refuse that.

## 3. Memory

Large sorts, joins and groups go to temporary files. These must still fit in memory:

- the keys of `DISTINCT` and `UNION`, and the values of `count(DISTINCT ...)`
- CTEs that are read twice, and tables that one part of a `WITH` statement changes and a later part reads
- one large partition of window functions other than `row_number`, `rank`, `dense_rank` and running sums
- results that `execute_sql` returns as a whole; cursors do not have this limit
- the keys while an index `USING FTS` is built; other indexes sort more than about 64 MB in temporary files
- the changes of a large `UPDATE` to a GIN index, until the statement ends

**Old versions of committed rows** take about 64 MB while a transaction that may need them is open. What is more goes to temporary files next to the database. `--old-rows-size` and the option `old_versions_bytes` change the limit. The old keys of indexes stay in memory.

## 4. Checkpoints and pauses

- **The log grows while a write transaction stays open.** A checkpoint needs a moment without uncommitted changes. New write transactions wait up to 100 ms for one, and then it is tried again 5 seconds later at the earliest. If there is no such moment, `checkpoint()` still returns `Ok`.
- **Writes on Windows get slower during hours of heavy mixed load.** In a test of 8 hours the slowest 1 % took 570 ms in the third and fourth hour and about 1 s in the last two. The longest single write took 6.5 s, and 2 statements ended with a lock timeout (SQLSTATE 55P03, after 5 s). It was the same with `beta.3`. On Linux, on a faster disk, the longest write took 1.7 s and no statement failed. The disk slows down under this load, and commits then wait for it, see [BETA4_COMPARISON.md](BETA4_COMPARISON.md#mixed-load-8-hours-pg-wire). A slow disk has a similar effect on Linux, see [BETA3_COMPARISON.md](BETA3_COMPARISON.md#mixed-load).

## 5. Processes and network

- Only one process can open a file for writing. Several processes can share a file that all of them open with `read_only`. Use the server if several processes write.
- The server has no TLS, and a password is sent as plain text. Do not make it reachable from the internet.
- The server gives the main database to clients under any name, and forgets these names when it restarts. So use `CREATE DATABASE` only with a name that no program uses for the main database.

## 6. Values in the bindings

- In C, `dt_column_int64()` gives whole seconds for a timestamp. `dt_column_double()` includes the fraction, down to microseconds.
- Node.js gives integers beyond 2^53 as `BigInt`, `NUMERIC` as text and timestamps as `Date`, which has milliseconds only.
- Python and Node.js cannot cancel a running statement; use `statement_timeout`.

## 7. Where others are faster or smaller

| Work | System | DovetailDB | Other |
|---|---|---:|---:|
| Deleting 50K rows with `CASCADE`, embedded | Linux | 329.6 ms | SQLite 147.5 ms |
| Deleting 50K rows with `CASCADE`, embedded | Windows | 405.1 ms | SQLite 251.3 ms |
| Inserting 100K rows with a foreign key, embedded | Linux | 137.9 ms | SQLite 79.3 ms |
| Inserting 100K rows with a foreign key, embedded | Windows | 184.8 ms | SQLite 117.4 ms |
| Triggers with foreign keys, embedded | Linux | 85.9 ms | SQLite 74.3 ms |
| Triggers with foreign keys, embedded | Windows | 115.5 ms | SQLite 94.1 ms |
| One lookup through a JSON index, embedded | both | 0.8 ms | SQLite 0.1 ms |
| Counting through an index, embedded | Linux | 7.3 ms | SQLite 3.9 ms |
| Reopening with 100K rows in the log | Linux | 8.3 ms | SQLite 4.7 ms |
| Reopening with 100K rows in the log | Windows | 22.4 ms | SQLite 14.1 ms |
| Size of the file, 1M rows | both | 38.2 MB | SQLite 32.0 MB |
| `JSON_TABLE`, server | Windows | 258.1 ms | PostgreSQL 205.1 ms |
| Adding a `CHECK`, server | Windows | 96.3 ms | PostgreSQL 72.1 ms |
| Transactions, 32 connections, server | Windows | 8,952/s | PostgreSQL 9,091/s with its default sync |

In one hour of mixed load on Linux with `beta.3`, reads through an index took 9.4 ms on average against 4.4 ms on PostgreSQL, writes of documents 5.5 against 4.6 ms, and the disk use rose to 2,645 against 1,822 MB. This was not measured again with `beta.4`.

RAM is higher than that of SQLite in most small scenarios. The complete list is in [BETA4_COMPARISON.md](BETA4_COMPARISON.md#where-we-are-behind).

## 8. What was not tested or failed

| Test | State |
|---|---|
| 8 hours of mixed load without a failed statement on Windows | FAIL: 2 lock timeouts, see [BETA4_COMPARISON.md](BETA4_COMPARISON.md#mixed-load-8-hours-pg-wire). Linux: PASS |
| 24 and 48 hours of mixed load | NOT RUN |
| SQLancer on Windows | NOT RUN |
| Machines with 16 or 32 vCPUs | NOT RUN |
| Speed on macOS | NOT RUN |
| psycopg, libpq and Dapper on Windows | NOT RUN |
| The programs DBeaver and pgAdmin themselves (their queries were tested) | NOT RUN |
| Full disk on Windows | NOT RUN |
| Full disk on Linux, and hard resets of a virtual machine | PASS with `10c5937`, NOT RUN with the engine since `beta.3` |
| Disks that lose data although they have confirmed a sync | NOT RUN |

## History: bugs found between 2026-12-22 and 2026-12-23

These entries are about `v0.2.0-beta.1`, `v0.2.0-beta.2` and builds between them. All of the bugs are fixed in `v0.2.0-beta.3`. Speeds and "local commit" describe the state at that time.

**Linux cloud validation of `f245187` (GCP `n2-standard-4`, 2026-12-22): PASS.** It contains every fix listed below. Workspace tests 137/137, tests built with failpoints 107/107, durability 9/9, crash failpoints 9/9, 6,000 random `ALTER TABLE` scenarios, 0 wrong reads in 18 concurrent cases, 0 of 1,057 crash images bad. Raw data: [alter_table/linux_4v/](cloud/hardening_10c5937/alter_table/linux_4v/). Windows cloud: PASS on Azure `Standard_D4s_v5`: workspace tests 137/137, durability 9/9, crash failpoints 9/9, 2,000 random `ALTER TABLE` scenarios. The concurrent read checks and crash images ran on Linux only. Raw data: [beta2_f245187/](cloud/beta2_f245187/).

**Cost of the fixes, `10c5937` → `f245187` (same machine, medians of 5 rounds):** index reads next to writers 95.7k → 52.0k per second (−46%), the writes next to them 267k → 136k (−49%), writes next to full table scans 2,615 → 1,377 (−47%). Inside transactions, index reads next to writers −34%, writes −10%. Point reads and single-threaded writes changed by −6% to +1%. `10c5937` could return wrong rows in such workloads. The last four fixes changed nothing measurable against `e68fac2`.

**FIXED in `dfbee13` (local commit, 2026-12-22):** 0/60 bad repro iterations, 103/103 workspace tests, 9/9 failpoint and 9/9 durability scenarios on local Windows. Linux cloud: PASS (see the start of this history). **P0 — lost updates under buffer-pool eviction (affects `10c5937` and earlier).** When the working set exceeds the buffer pool and 2+ writers run concurrently, a page can be evicted and its frame reused between the evictor's `pin_count == 0` check and the page-table unmap. A late pinner then works on the wrong page. Acknowledged autocommit `UPDATE`s are silently lost (`integrity_check` still reports `ok`); one repro run also returned `Corruption("Unexpected EOF reading page ...")`. Present since `c4d0dec` (v0.1.0). Local Windows repro: `10c5937` lost updates in 44/60 iterations (86 updates), a scratch copy with the proposed fix in 0/60. Not seen with 1 writer or with data that fits the pool. Evidence: [eviction_race/](cloud/hardening_10c5937/eviction_race/) (`repro.rs`, `results.txt`, `proposed_fix.patch`).

**FIXED in `3ae77a6` (local commit, 2026-12-22) — stale reads and skipped pages during checkpoints.** With a small pool, readers active during a checkpoint could reload an outdated page, or move a dirty page so that the checkpoint skipped it before the WAL was reset. Local Windows repro: `dfbee13` 30/30 bad iterations (240 stale reads), fixed 0/30. Evidence: [checkpoint_race/](cloud/hardening_10c5937/checkpoint_race/). Linux cloud: PASS (see the start of this history).

**FIXED in `99c723d` (local commit, 2026-12-22) — WAL recovery could misplace rows.** `BTree::insert_batch` remembered the right leaf after a split even when the key went to the left leaf, so the next key could be stored in the wrong leaf and become unreachable by point lookup. A crash after interleaved concurrent inserts could therefore hide acknowledged rows. Also present in `10c5937`. Local Windows, 100 real process kills, each crash image recovered by both versions: `3ae77a6` 9/100 bad (9 acknowledged rows unreachable by id), `99c723d` 0/100. Simulated crashes: 55/300 vs 0/300. Evidence: [recovery_btree/](cloud/hardening_10c5937/recovery_btree/). Linux cloud: PASS (see the start of this history).

- `mid_group_commit_kill` catches this bug only intermittently, so earlier PASS results on older commits are not conclusive.
- The fix does not repair databases already recovered by an older version. `verify_integrity` reports the misplaced rows (`key violates parent lower bound`).

**FIXED in `ce79d1d` (local commit, 2026-12-22) — transactions starting during a checkpoint.** An explicit transaction could write while a checkpoint was flushing. After a crash, rolled-back values could reappear and acknowledged commits could be missing. Local Windows, side by side: `99c723d` 79/868 crash images bad (80 rolled-back values, 12 lost commits), `ce79d1d` 0/866. Evidence: [txn_checkpoint_race/](cloud/hardening_10c5937/txn_checkpoint_race/). Linux cloud: PASS (see the start of this history).

**FIXED in `e5e306b` (local commit, 2026-12-22) — `VACUUM` lost concurrent writes.** Rows committed by another connection while `VACUUM` ran were missing afterwards, without any error. Local Windows: `ce79d1d` 40/40 runs bad, fixed 0/100. With a transaction open, `VACUUM` also freed pages that the checkpoint on disk still referenced, so a crash could corrupt a table; fixed in the same commit. **All statements now wait while a full `VACUUM` runs.** Evidence: [ddl_vacuum_open/](cloud/hardening_10c5937/ddl_vacuum_open/). Linux cloud: PASS (see the start of this history).

**FIXED in `daaa21b` (local commit, 2026-12-22) — crash after DDL while a write transaction is open.** The database could not be opened after such a crash (`Unexpected EOF reading page`). Local Windows: `ce79d1d` 40/40 runs bad, fixed 0/100. Regression tests also cover indexes, views, `DROP`, new JSON keys and DDL inside its own transaction; triggers use the same code path but have no crash test. Evidence: [ddl_vacuum_open/](cloud/hardening_10c5937/ddl_vacuum_open/). Linux cloud: PASS (see the start of this history).

- `ALTER TABLE` and `TRUNCATE` now return an error while any transaction has uncommitted writes, including the caller's own. Before, they appeared to succeed without being durable.
- An index created since the last checkpoint is rebuilt from its table during crash recovery, so that recovery takes longer on large tables. Rebuild time: `NOT RUN`.
- A database that crashed before that checkpoint should not be opened with an older engine version, which does not know the rebuild marker.

**FIXED in `addb4cd` (local commit, 2026-12-22) — `CREATE INDEX` missed rows being changed.** Rows changed by an open transaction, or written by other connections during the build, were missing from the index, so queries using it silently returned incomplete results. Local Windows, writes during the build: 15/15 indexes incomplete before, 0/15 fixed (B-tree and full-text each). Regression tests compare every index type with a freshly built one. Indexes that are already incomplete are not repaired: drop and recreate them. **All statements now wait while `CREATE INDEX` runs.** Evidence: [index_open_txn/](cloud/hardening_10c5937/index_open_txn/). Linux cloud: PASS (see the start of this history).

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

**FIXED in `9924d5e` (local commit, 2026-12-22) — concurrent writers lost GIN and full-text index entries.** Two writers changing different rows could overwrite each other's shared index list. The rows stayed missing from index queries permanently, and `integrity_check` still reported `ok`. Local Windows, 4 writers and 400 rows: 10/10 runs lost rows before, for GIN and full-text; 0/10 after. The bug also exists in `ce79d1d`; earlier commits were not tested. Indexes that already lost entries are not repaired: drop and recreate them. Evidence: [index_concurrent_writes/](cloud/hardening_10c5937/index_concurrent_writes/). Linux cloud: PASS (see the start of this history).

**FIXED in `72a4893` (local commit, 2026-12-22) — index lookups missed older row versions.** A reader that had to see the previous value of a row (change not committed yet, or committed after the reader's transaction started) did not find the row through an index, and foreign key checks could miss child rows. All five index types now return the same rows as an unindexed query. Under concurrent writes, readers inside a transaction had 0 wrong results in every index case. Workspace tests 121/121, failpoints 9/9, durability 9/9 on local Windows. Evidence: [index_snapshot_reads/](cloud/hardening_10c5937/index_snapshot_reads/). Linux cloud: PASS (see the start of this history).

**FIXED in `30a02ca` (local commit, 2026-12-22) — P0: `ALTER TABLE` broke indexes, constraints and open transactions.** After `DROP COLUMN`, indexes on later columns pointed to the wrong column and queries silently missed rows. `RENAME COLUMN` left the old name in partial indexes, `CHECK` constraints and foreign keys, so later writes failed. `ADD COLUMN ... NOT NULL` without a default was accepted on a table with rows. Transactions that were already open could not read changed rows. All of this existed in `ac63aea` and probably in every earlier version (`NOT RUN`). Tables already damaged by `DROP COLUMN` are not repaired: drop and recreate their indexes; `integrity_check` now reports them. Evidence: [alter_table/](cloud/hardening_10c5937/alter_table/). Linux cloud: PASS (summary above).

- `DROP COLUMN` now also drops the indexes and `CHECK`/`UNIQUE` constraints that use the column, and fails if a foreign key of another table refers to it.
- `RENAME TO` fails while the table has triggers. Views and trigger bodies that mention a renamed or dropped column are not updated.
- A cursor that was opened before an `ALTER TABLE` returns an error at its next read from the table.

**FIXED in `21d4db6` (local commit, 2026-12-22) — a rename could be undone by reopening.** If a rename directly followed another schema change or checkpoint, it was not written to disk. The old table or column name came back when the database was opened again. Also present in `ac63aea`. Evidence: [alter_table/](cloud/hardening_10c5937/alter_table/). Linux cloud: PASS (summary above).

**FIXED in `ff9fb0b` (local commit, 2026-12-22) — an index on a JSON path did not find numbers and booleans.** An old database file with such an index: 4 of 5 queries found 0 rows instead of 300 or 600; opened with the new version, all 5 are right, because these indexes are rebuilt when the file is opened (the time this takes on large tables is `NOT RUN`). Older engine versions cannot read an index in the new format. Evidence: [alter_table/](cloud/hardening_10c5937/alter_table/). Linux cloud: PASS (summary above).

**FIXED in `f245187` (local commit, 2026-12-22) — `integrity_check` reported `ok` for wrong indexes.** It never looked into GIN and full-text indexes and compared only the number of entries of the others. It now compares every entry of every index with the table. Earlier `integrity_check = ok` results therefore say nothing about index contents. Evidence: [alter_table/](cloud/hardening_10c5937/alter_table/). Linux cloud: PASS (summary above).

- All statements wait while the full check runs. Its duration on large databases is `NOT RUN`. `quick_check` does not compare index contents.
- GIN and full-text indexes are skipped, without a message, while a transaction has uncommitted writes. The ranking statistics of full-text indexes are not checked. Temporary tables are not checked.

**FIXED in `e68fac2` (local commit, 2026-12-22) — index queries were slow when old row versions piled up.** B-tree / GIN / full-text queries per second on local Windows (medians of 4 runs): 100 old versions 18.0k / 9.0k / 7.7k → 73.9k / 50.7k / 62.8k; 10,000 old versions 212 / 105 / 90 → 58.9k / 41.3k / 41.4k. Writes and queries without old versions show no clear change; index reads with 4 threads measured 7% lower, within the variation seen between runs. Remaining cost: the first query on an index after many changes reads all new old versions once (B-tree / GIN / full-text: 5 / 10 / 24 ms for 10,000, 72 / 199 / 393 ms for 100,000), and other queries on that index wait for it. The keys use extra memory until the old versions are gone; `version_store_bytes` does not include them and their size was not measured (`NOT RUN`). Workspace tests 128/128, failpoints 9/9, durability 9/9. Evidence: [index_old_versions/](cloud/hardening_10c5937/index_old_versions/). Linux cloud: PASS (see the start of this history).

**FIXED in `72eeefc` (local commit, 2026-12-22) — queries without an index returned wrong rows during concurrent rollbacks.** Before, 1,081 of 35,879 reads outside a transaction and 150 of 21,076 inside one were wrong; now 0 of 23,926 and 0 of 15,447. Star joins, JSON scans and foreign key checks without an index did not look for older row versions at all; fixed too. Evidence: [scan_snapshot_reads/](cloud/hardening_10c5937/scan_snapshot_reads/). Linux cloud: PASS (see the start of this history).

**FIXED in `ac63aea` (local commit, 2026-12-22) — reads outside a transaction could rarely miss a row during concurrent writes.** Before, up to 33 of 39,900 reads were wrong; now 0 in all 18 cases. Workspace tests 125/125, failpoints 9/9, durability 9/9 on local Windows. Median cost (6 runs in alternating order): index queries 4–9% slower, single-threaded updates 4%, table scans no clear loss. Evidence: [scan_snapshot_reads/](cloud/hardening_10c5937/scan_snapshot_reads/). Linux cloud: PASS (see the start of this history).

**Known cost of `ac63aea` — deletes next to reads leave markers until `VACUUM`.** A delete outside a transaction that runs at the same time as a read now marks the row as deleted instead of removing it. This already happened while a transaction was open. Workloads with many deletes and constant reads need `VACUUM` to get the space back. Size and speed effect: `NOT RUN`.
