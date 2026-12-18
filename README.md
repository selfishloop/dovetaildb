# DovetailDB

Modern, local embedded RDBMS written in Rust with native C-ABI (`dovetail.h` + `dovetail_ffi.dll`), designed to beat SQLite across OLTP, concurrent durable WAL writes, native JSONB, and multi-table JOIN workloads.

## Architecture Highlights

- **16KB Hinted B+Tree + LZ-Compressed Overflow Pages + S3-FIFO Buffer Pool:** 4-byte big-endian prefix hints inside slotted pages keep binary search in L1 cache; chained `Overflow` pages transparently LZ-compress and store arbitrarily large rows/JSON/BLOBs (> 4 KB) with checkpoint-safe deferred page reclamation (`VACUUM`); scan-resistant S3-FIFO prevents full scans from evicting hot index pages.
- **Multi-Process OS File Locking + Authenticated Encryption at Rest:** Exclusive OS-level file locking (`LockFileEx` on Windows / `flock` on Unix) prevents concurrent multi-process corruption; optional zero-dependency **RFC 8439 ChaCha20-Poly1305 AEAD** encrypts & authenticates every `.dtdb` data page and `.dtwal` WAL record on disk (rejecting wrong keys, page swapping, and 1-bit tampering).
- **Schema-Aware Row Format, German Strings & Native Fixed/Binary Column Types:** `O(1)` fixed-offset column access without scanning preceding columns; 16-byte Umbra-style inline headers avoid pointer chases for strings `<= 12B`; native fixed-width binary storage for **exact 120-bit fixed-point `DECIMAL(p, s)`** (16B, zero floating-point drift), **`DATE`** (4B days), **`TIME`** (8B µs), **`UUID`** (16B RFC 4122 raw bytes), and **`ARRAY` (`INT[]`/`TEXT[]`)** with `ARRAY[...]`, 1-based `arr[i]` subscripting, `ARRAY_LENGTH`/`CARDINALITY`/`ARRAY_APPEND`/`ARRAY_CAT`/`ARRAY_CONTAINS`, and `UNNEST(...)`.
- **Pre-Allocated Physiological WAL + Group Commit + Auto-Checkpoint + ARIES-lite Recovery:** Logs compact row deltas (hardware SSE4.2 CRC32C), merges concurrent durable commits into a single sequential write + `fsync`, persists `JsonKeyDict` durably on key interning, and recovers cleanly from mid-record torn writes (verified by deterministic crash-fuzz oracle testing).
- **MVCC Snapshot Isolation (`dovetail-txn` & `Connection`):** Lock-free snapshot readers, 64-shard fine-grained row write locks, First-Committer-Wins conflict detection, stateful SQL `BEGIN / COMMIT / ROLLBACK` + nested `SAVEPOINT / ROLLBACK TO SAVEPOINT / RELEASE SAVEPOINT` sessions with full DML parity (`CHECK`, `CREATE UNIQUE INDEX`, composite PKs, transactional `ON UPDATE`/`ON DELETE CASCADE`, `UPDATE ... FROM`, `DELETE ... USING`, and transactional `BEFORE`/`AFTER` triggers), automatic `Drop` rollback, and watermark-based version GC.
- **Persistent Secondary Indexes, `CREATE UNIQUE INDEX`, Partial Indexes, Full-Text Search (FTS + BM25) & Native Binary JSON (`DJB`):** Persistent catalog for **Scalar B+Tree** (`=`, `BETWEEN`/range scan, incl. `DECIMAL`/`DATE`/`TIME`/`UUID`), **Composite Multi-Column B+Tree** (`CREATE INDEX ON t (a, b, ...)` with leftmost-prefix lookup), **`CREATE UNIQUE INDEX`** (single, composite, JSON expression, and partial `WHERE ...`, enforced on backfill, `INSERT`, `UPDATE`, and `ON CONFLICT`), **Partial Indexes** (`CREATE INDEX ... WHERE <predicate>`), `DROP INDEX`, **JSON Path Expression B+Tree**, **GIN Inverted Path** (`@>`, `<@`, `?`), and **Packed Positional Full-Text Search (`USING FTS`)** indexes with Turkish/Unicode normalization, `@@` / `fts_match` / `fts_rank` (Okapi BM25) / `fts_snippet`, prefix (`term*`), boolean (`AND`/`OR`/`-exclude`), and exact `"phrase"` search, plus live `UPDATE`/`DELETE` stale-entry cleanup.
- **Zero-Dep SQL Engine + Bloom-Filtered Hash Join (`dovetail-sql`, `dovetail-db::exec`):** `INNER`/`LEFT`/`RIGHT`/`FULL OUTER`/`CROSS`/`NATURAL` JOIN & `JOIN ... USING (...)`, `UPDATE ... FROM` & `DELETE ... USING`, `DISTINCT ON (...)`, `GROUP BY ROLLUP / CUBE / GROUPING SETS`, `AGG(...) FILTER (WHERE ...)`, `STRING_AGG`/`GROUP_CONCAT`, `JSONB_AGG`/`ARRAY_AGG`, `WITH` & `WITH RECURSIVE` CTEs, Persistent `CREATE [OR REPLACE] VIEW` / `DROP VIEW`, **Persistent `CREATE TRIGGER` (`BEFORE`/`AFTER` `INSERT`/`UPDATE`/`DELETE` with `NEW`/`OLD`)** & `DROP TRIGGER`, **Window Functions** (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `NTILE`, `PERCENT_RANK`, `CUME_DIST`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`, `SUM`/`COUNT`/`AVG`/`MIN`/`MAX` `OVER (PARTITION BY ... ORDER BY ... ROWS BETWEEN ... AND ...)`), **UPSERT** (`INSERT ... ON CONFLICT DO UPDATE / DO NOTHING` with `EXCLUDED.<col>`), `INSERT INTO ... SELECT`, `RETURNING` on `INSERT`/`UPDATE`/`DELETE`, **Constraints** (`CHECK (...)`, composite `PRIMARY KEY (a, b)` & `UNIQUE (a, b)`, **Foreign Keys** `REFERENCES ... ON DELETE/ON UPDATE RESTRICT | CASCADE | SET NULL`, `SERIAL`/`AUTO_INCREMENT`/`DEFAULT`), **Full DDL** (`CREATE [TEMP] TABLE`, `CREATE TABLE AS SELECT`, `ALTER TABLE ADD/DROP/RENAME COLUMN & RENAME TO`, `TRUNCATE TABLE`, `DROP TABLE/INDEX/VIEW/TRIGGER`), **Date/Time, Regex, Math & String Suite** (`NOW()`, `CURRENT_TIMESTAMP`, `CURRENT_DATE`, `DATE_TRUNC`, `EXTRACT`, `INTERVAL`, `~`/`~*`/`!~`/`!~*`, `ILIKE`, `CONCAT`/`CONCAT_WS`/`LEFT`/`RIGHT`/`LPAD`/`RPAD`/`SPLIT_PART`/`POSITION`, `ROUND`/`FLOOR`/`CEIL`/`POWER`/`SQRT`/`MOD`/`RANDOM`/`GEN_RANDOM_UUID`), **Catalog & Ops** (`EXPLAIN ANALYZE`, `SHOW TABLES/VIEWS/INDEXES/TRIGGERS`, `DESCRIBE`, `PRAGMA`, `information_schema.*`, `pg_catalog.pg_tables`, `sqlite_master`, `COPY ... FROM/TO CSV`), Derived Tables, `IN`/`EXISTS`/Correlated/Scalar Subqueries, `UNION`/`INTERSECT`/`EXCEPT`, `COUNT/SUM/AVG(DISTINCT ...)`, `LATERAL jsonb_each`/`jsonb_array_elements` JSON Table-Valued JOINs, `ANALYZE`, Pipelined Streaming Star-Join + Hash Aggregate, Index Nested Loop Join, Predicate Pushdown, OLTP PK Fast-Path, `VACUUM` & **Online Hot Snapshot Backup (`VACUUM INTO '<path>'`)**, **Multi-Statement SQL Batch Execute** (`execute_sql` / `execute_sql_batch` with quote-, comment-, and trigger-aware `;` splitting), and `PreparedStatement`.
- **Native C-ABI & Language Bindings (`dovetail-ffi`, Python, Node.js):** Opaque `dt_db*` / `dt_stmt*` API (`include/dovetail.h`) with `dt_open_encrypted`, `dt_begin`/`dt_commit`/`dt_rollback`, `dt_bind_blob`/`dt_column_blob`, plus zero-dependency **Python** (`bindings/python/dovetaildb.py`) and native **Node-API** (`bindings/nodejs/`) bindings.

## Workspace Layout

- `crates/dovetail-common` — Shared types, `TableSchema` O(1) layout, `GermanHeader`, hardware SSE4.2 CRC32C, RFC 8439 ChaCha20-Poly1305 AEAD & fast LZ block codec
- `crates/dovetail-storage` — 16KB positional-I/O `Pager` (with optional AEAD encryption), OS `FileLock`, S3-FIFO `BufferPool`, LZ-compressed `Overflow`, `RowView`, Hinted `BTree`
- `crates/dovetail-wal` — Pre-allocated physiological WAL (with optional AEAD encryption), Leader-Follower Group Commit, ARIES-lite Recovery
- `crates/dovetail-txn` — MVCC Snapshot Isolation, 64-shard `RowLockManager`, HyPer-style `VersionStore` & GC
- `crates/dovetail-json` — Compact `DJB` v2 codec, `JsonKeyDict`, PostgreSQL JSONB operators & GIN tokenizer
- `crates/dovetail-sql` — Zero-dependency SQL lexer, AST, and recursive-descent parser
- `crates/dovetail-db` — Embedded `Database`, `Connection`, `Transaction`, SQL planner/executor, Hash Join, Expression/GIN indexes, deterministic crash-fuzz suite
- `crates/dovetail-ffi` — Native C-ABI library (`cdylib`/`rlib`) + [include/dovetail.h](include/dovetail.h)
- `bindings/python` — Zero-dep `ctypes` Python binding ([dovetaildb.py](bindings/python/dovetaildb.py))
- `bindings/nodejs` — Zero-dep native Node-API v8 addon + ESM wrapper ([index.mjs](bindings/nodejs/index.mjs))
- `cli/dovetail-cli` — Interactive SQL REPL CLI

## Build, Test & Benchmarks

```powershell
cargo test --workspace
python bindings/python/test_dovetaildb.py
node bindings/nodejs/test.mjs
cargo run --release -p dovetail-db --example bench_vs_sqlite
cargo run --release -p dovetail-db --example bench_mvcc_json_vs_sqlite
cargo run --release -p dovetail-db --example bench_sql_joins_vs_sqlite
cargo run --release -p dovetail-db --example bench_fts_vs_sqlite
cargo run --release -p dovetail-db --example bench_txn_vs_sqlite
cargo run --release -p dovetail-cli -- mydata.dtdb
```
