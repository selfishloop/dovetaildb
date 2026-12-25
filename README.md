<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/banner-light.png">
  <img alt="DovetailDB — Zero-Dependency Embedded RDBMS in Rust" src="docs/assets/banner-light.png" width="100%">
</picture>

<br/>

[![CI](https://img.shields.io/github/actions/workflow/status/selfishloop/dovetaildb/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=white&label=CI)](https://github.com/selfishloop/dovetaildb/actions/workflows/ci.yml)
[![Release: v0.2.0-beta.2](https://img.shields.io/badge/Release-v0.2.0--beta.2-F7941D?style=for-the-badge)](https://github.com/selfishloop/dovetaildb/releases)
[![Language: Rust](https://img.shields.io/badge/Rust-Zero_Dependencies-0A2240?style=for-the-badge&logo=rust&logoColor=white)](Cargo.toml)
[![Tests: 137/137 Passing](https://img.shields.io/badge/Tests-137%2F137_Passing-10B981?style=for-the-badge)](#build-test--benchmarks)
[![C-ABI](https://img.shields.io/badge/C--ABI-dovetail.h%20%7C%20Python%20%7C%20Node.js-0066CC?style=for-the-badge)](include/dovetail.h)
[![PG Wire v3](https://img.shields.io/badge/PostgreSQL_Wire-v3.0_Experimental-0099E5?style=for-the-badge&logo=postgresql&logoColor=white)](crates/dovetail-pgwire)
[![Encryption](https://img.shields.io/badge/AEAD-ChaCha20--Poly1305-F7941D?style=for-the-badge)](#data-integrity--power-loss-durability)

**A modern, zero-external-dependency embedded RDBMS written in Rust** — engineered from scratch with a 16 KB Hinted B+Tree (`KEY8`/`KEY17` prefix-compressed leaves & compact rows), Group-Commit Physiological WAL, MVCC with PostgreSQL's isolation levels, Scan-Resistant S3-FIFO Buffer Pool, K-Way External Merge-Sort Spill, Native Binary JSONB (`DJB`) + Bucketed GIN, Okapi BM25 Full-Text Search, Persistent Doublewrite Buffer (`.dtdwb`), ChaCha20-Poly1305 AEAD encryption, native C-ABI, and an experimental PostgreSQL Wire Protocol v3.0 adapter.

[Benchmarks](#-benchmarks-vs-sqlite-wal-v020-beta1) · [Architecture](#-architecture) · [Power-Loss Durability](#-data-integrity--power-loss-durability) · [Quickstart](#-quickstart) · [Full 32-Scenario Report (Linux & Windows)](docs/BENCHMARKS.md)

</div>

> **Note (`v0.2.0-beta.2` Pre-release):** This release fixes data loss, wrong query results and crash recovery bugs that `v0.2.0-beta.1` has. Please upgrade, and read this first:
>
> - Back up the database before you upgrade. `beta.1` cannot always open a file that `beta.2` has written, because indexes on JSON paths have a new format.
> - Indexes that `beta.1` damaged are mostly not repaired by the upgrade. Run `PRAGMA integrity_check`, which now compares the contents of indexes with their tables, then drop and recreate the indexes it reports.
> - Index reads next to concurrent writers, and those writes, are about half as fast as in an earlier build that could return wrong rows. This is a target for the next beta.
> - Open limits and all fixes: [KNOWN_LIMITATIONS.md](docs/validation/KNOWN_LIMITATIONS.md). No long soak test has been run yet.
>
> **Since `v0.2.0-beta.1`:** That release introduced Compact Row v3 (`COMPACT_I32`, `IMPLICIT_VARLEN`, `FROZEN` 1B MVCC headers), `LEAF_FLAG_KEY8_PREFIX` / `LEAF_FLAG_KEY17_PREFIX` B+Tree leaves, and `BatchOps` WAL encoding. On-disk database files created with `v0.1.x` are **not** compatible and must be recreated or migrated.

---

## ⚡ `v0.2.0-beta.2` at a glance

Median results on 4 vCPU cloud machines. All scenarios, both systems and the raw data: [BETA2_COMPARISON.md](docs/validation/BETA2_COMPARISON.md).

| Workload (Linux, per second) | DovetailDB | Compared with | |
| :--- | ---: | ---: | ---: |
| 32 connections, reads | **154,937** | PostgreSQL 18: 92,780 | **1.67×** |
| 32 connections, 70% reads and 30% writes | **73,610** | PostgreSQL 18: 61,631 | **1.19×** (Windows: 0.51×) |
| Join of 3 tables, 50K rows | **146** | PostgreSQL 18: 57 | **2.54×** |
| 32 connections, durable writes | 25,018 | PostgreSQL 18: **35,989** | 0.70× |
| Embedded, writes next to index reads | **99,298** | SQLite: 37,024 | **2.7×** |
| Embedded, index reads next to writes | 54,402 | SQLite: **164,785** | 0.33× |
| Embedded, writes next to full table scans | 1,386 | SQLite: **58,099** | 0.02× |

Against SQLite, DovetailDB is at least as fast in 24 of 32 benchmark scenarios on Linux and 25 of 32 on Windows.

---

## ⚡ Benchmarks vs SQLite (WAL) — `v0.2.0-beta.1`

All measurements come from our reproducible 32-scenario isolated-process benchmark harness ([`bench_harness`](crates/dovetail-db/examples/bench_harness/main.rs)) with alternating A/B runs, equal total SQLite cache budgets (`cache=equal-total`), verified exact query result equivalence, and automatic post-stress `PRAGMA integrity_check`. **Linux x64 and Windows x64 results are measured and reported separately** (OS page cache warm/unflushed; isolated process per run).

### Linux x64 Highlights (`Ubuntu 24.04`, GCP `n2-standard-4`, 4 vCPU, `ext4` `pd-ssd`, SQLite `3.45.1`, 3-Round Median — **27/31 wins/ties**)

| Category | Benchmark | DovetailDB | SQLite 3.45.1 (WAL) | Speedup | Peak RAM (DT vs SQ) | Disk (DT vs SQ) |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| **Core OLTP** | 10K Prepared SQL PK Reads | **4.8 ms** | 20.3 ms | **4.26×** | 7.2 vs 5.0 MiB | 1.1 vs 0.2 MiB |
| **Core OLTP** | 10K PK Reads (`C-ABI .so` vs `.so`) | **6.3 ms** | 20.2 ms | **3.23×** | 8.1 vs 5.0 MiB | 1.1 vs 0.2 MiB |
| **Group Commit** | Durable Commit 8W × 50 (`WAL+FULL`) | **47.9 ms** *(p99: 1.89 ms)* | 789.1 ms *(p99: 331.1 ms)* | **16.47×** | 5.7 vs 6.3 MiB | 0.3 vs 0.0 MiB |
| **Group Commit** | Durable Commit 8W (`SQ AppMutex`) | **45.0 ms** *(p99: 1.79 ms)* | 450.2 ms *(p99: 159.0 ms)* | **10.00×** | 5.5 vs 6.3 MiB | 0.3 vs 0.0 MiB |
| **Mixed OLTP** | YCSB Mixed 8R+4W (`WAL+FULL`) | **41.6 ms** *(w_p99: 1.77 ms)* | 390.3 ms *(w_p99: 80.1 ms)* | **9.38×** | 9.1 vs 7.8 MiB | 1.3 vs 1.1 MiB |
| **Steady-State** | Auto-Checkpoint Open-Loop (`16M`) | **ol_p99: 1.43 ms** *(max: 2.4)* | ol_p99: 12.21 ms *(max: 13.2)* | **8.5× p99** | 21.1 vs 15.3 MiB | **10.8 vs 10.8 MiB** |
| **1M Scale** | 1M SQL `INSERT` (`4096/txn`) + ckpt | **999.6 ms** | 1,456.0 ms | **1.46×** | 85.6 vs 71.4 MiB | 87.8 vs 72.2 MiB |
| **1M Scale** | 1M SQL `SELECT *` (`5 col, 16M pool`) | **134.8 ms** | 272.2 ms | **2.02×** | **21.3 vs 21.3 MiB** | 87.8 vs 72.1 MiB |
| **1M Scale** | 1M SQL `COUNT+SUM` & `GROUP BY` | **200.2 ms** | 591.0 ms | **2.95×** | **69.9 vs 116.8 MiB** | 87.8 vs 72.1 MiB |
| **Spill & Sort** | 300K×50K `JOIN+GB+Sort` (`16M pool`) | **177.8 ms** | 741.5 ms | **4.17×** | **30.6 vs 44.4 MiB** | 19.3 vs 15.8 MiB |
| **Spill & Txn** | 50 MiB Single Txn `RB+CMT` (`16M pool`) | **324.8 ms** | 792.7 ms | **2.44×** | 22.1 vs 21.5 MiB | **8.4 vs 59.1 MiB** |
| **Cache & Random** | 250K Shuffled PK (`16M`) + Zipf | **840.2 ms** | 2,575.5 ms | **3.07×** | 29.2 vs 23.5 MiB | 22.9 vs 15.6 MiB |
| **Cache & Random** | S3-FIFO 128M Scan vs 8M Hot (`16M`) | **79.0 ms** *(100% hit)* | 231.6 ms | **2.93×** | 76.3 vs 71.4 MiB | **140.6 vs 172.3 MiB** |
| **JSONB & FTS** | 50K FTS Index Build + Top-20 BM25 | **134.3 ms** *(top20: 0.59 ms)* | 193.4 ms *(top20: 9.19 ms)* | **1.44×** | 41.6 vs 29.6 MiB | 13.6 vs 10.4 MiB |
| **JSONB & FTS** | GIN+FTS `15K→5K Upd→5K Del+VAC` | **247.7 ms** | 516.5 ms | **2.09×** | 18.5 vs 10.1 MiB | 2.2 vs 2.0 MiB |
| **Maintenance** | Churn `100K→Upd/Del→VACUUM` | **212.8 ms** *(vac: 40.1 ms)* | 233.8 ms *(vac: 47.0 ms)* | **1.10×** | 34.2 vs 15.7 MiB | 5.6 vs 5.1 MiB |

### Windows x64 Highlights (`16 threads`, SQLite `3.49.1` — **28/31 wins/ties**)

| Benchmark | DovetailDB | SQLite 3.49.1 (WAL) | Speedup | Peak RAM (DT vs SQ) | Disk (DT vs SQ) |
| :--- | ---: | ---: | ---: | ---: | ---: |
| 10K Prepared SQL PK Reads / C-ABI `.dll` | **4.6 ms / 6.1 ms** | 29.5 ms / 29.8 ms | **6.37× / 4.84×** | 8.1 vs 5.5 MiB | 1.1 vs 0.2 MiB |
| Durable Commit 8W (`FULL`) / `SQ AppMutex` | **36.9 ms / 36.6 ms** | 282.5 ms / 162.9 ms | **7.65× / 4.45×** | 7.5 vs 9.1 MiB | 0.3 vs 0.0 MiB |
| 1M SQL `INSERT` / `SELECT * (16M)` | **491.8 ms / 109.5 ms** | 1,125.9 ms / 219.9 ms | **2.29× / 2.01×** | **23.0 vs 25.4 MiB** | 87.8 vs 72.1 MiB |
| 300K×50K `JOIN+GB+Sort` (`16M pool`) | **136.7 ms** | 517.3 ms | **3.78×** | **30.1 vs 39.3 MiB** | 19.3 vs 15.8 MiB |
| 50K FTS Build + Top-20 / GIN+FTS Churn | **79.3 ms / 224.0 ms** | 142.6 ms / 348.5 ms | **1.80× / 1.56×** | 44.3 / 20.3 MiB | 13.6 / 2.2 MiB |
| 250K Shuffled PK (`16M`) / 2× Secondary Idx | **689.1 ms / 127.9 ms** | 1,581.6 ms / 234.3 ms | **2.30× / 1.83×** | 31.7 / 19.3 MiB | 22.9 / 6.7 MiB |

> **Honest Trade-offs:** SQLite remains faster on uncheckpointed crash WAL open (`100K WAL Replay`: 21.7 vs 4.9 ms on Linux, because DovetailDB replays logical row ops while SQLite builds a `-shm` header index), slightly ahead on `Long Snapshot + 20K Hot Upd` (21.8 vs 17.8 ms on Linux due to `.dtdwb` doublewrite `fsync`), and allows multi-process direct file writers via `-shm` (DovetailDB uses single-writer exclusive `.lock` + unlimited concurrent `read_only` readers, with `dovetail-pgwire` for multi-process access).
>
> 📄 See all **32/32 Linux x64 and Windows x64 tables**, IQR spreads, `compile_options`, and WA/SA/RA telemetry in **[docs/BENCHMARKS.md](docs/BENCHMARKS.md)**.

---

## 🆚 Feature Comparison: DovetailDB vs SQLite vs PostgreSQL

| Capability | DovetailDB | SQLite 3.49 | PostgreSQL |
| :--- | :---: | :---: | :---: |
| Embedded single-process zero-setup deployment | ✅ | ✅ | ❌ *(server)* |
| **Zero external dependencies** (pure Rust core) | ✅ | ✅ *(C)* | ❌ |
| Concurrent multi-writer MVCC + Group Commit WAL | ✅ *(64-shard locks)* | ❌ *(single writer)* | ✅ |
| PostgreSQL JSONB operators (`->`, `->>`, `@>`, `<@`, `?`, `?\|`, `?&`, `#>>`, `\|\|`, `-`) | ✅ | ⚠️ *(partial)* | ✅ |
| GIN Inverted JSONB Index + JSON Path Expression Index | ✅ | ⚠️ *(expr only)* | ✅ |
| Built-in Full-Text Search with Okapi BM25 + Turkish/Unicode normalization | ✅ | ✅ *(FTS5)* | ✅ *(tsvector)* |
| Native `DECIMAL(p,s)` (120-bit), `UUID`, `DATE`, `TIME`, `ARRAY` + `UNNEST` | ✅ | ❌ *(dynamic affinity)* | ✅ |
| Double-buffered A/B Meta Page + InnoDB-style Doublewrite Buffer (`.dtdwb`) | ✅ | ⚠️ *(journal/WAL)* | ✅ *(FPW)* |
| Built-in **ChaCha20-Poly1305 AEAD** encryption at rest (pages + WAL) | ✅ *(free, built-in)* | 💰 *(paid SEE)* | ⚠️ *(ext/FS)* |
| `PRAGMA integrity_check` / `VACUUM INTO` online hot backup | ✅ | ✅ | ⚠️ *(pg_basebackup)* |
| Native C-ABI + Python + Node.js bindings | ✅ | ✅ | ✅ *(libpq)* |
| **PostgreSQL Wire Protocol v3.0** (`psql`, DBeaver, DataGrip, `psycopg`, `pg`) | ⚠️ *(experimental)* | ❌ | ✅ |

---

## 🏛️ Architecture

DovetailDB is organized as a modular Rust workspace with **zero third-party crate dependencies**, keeping compile times fast, binary footprints tiny, and every byte on disk fully auditable.

```mermaid
flowchart TB
    subgraph Clients["Client Interfaces & Protocols"]
        RUST["Rust Embedded API<br/>(Database / Connection / Transaction)"]
        FFI["Native C-ABI (dovetail_ffi.dll/.so)<br/>Python · Node.js N-API · C/C++"]
        PGW["PostgreSQL Wire v3.0<br/>(dovetail-pgwire · DBeaver · psql)"]
        CLI["Interactive SQL REPL<br/>(dovetail-cli)"]
    end

    subgraph Query["Query & Transaction Engine (dovetail-sql · dovetail-db · dovetail-txn)"]
        SQL["Zero-Dep SQL Parser & Planner<br/>CTEs · Windows · UPSERT · Triggers · Views"]
        JOIN["Bloom-Filtered Hash Join<br/>Index Nested Loop · Pipelined Star-Join"]
        MVCC["MVCC: Read Committed · Repeatable Read · Serializable<br/>64-Shard RowLockManager · VersionStore GC"]
        JSONFTS["Native Binary JSON (DJB + GIN)<br/>& Positional BM25 FTS Engine"]
    end

    subgraph Storage["Crash-Safe Storage & WAL (dovetail-storage · dovetail-wal)"]
        BTREE["16 KB Hinted B+Tree<br/>4B Prefix Hints · LZ Overflow · German Strings"]
        POOL["Scan-Resistant S3-FIFO Buffer Pool<br/>NO-STEAL Uncommitted Page Guard"]
        WAL["Pre-Allocated Physiological WAL<br/>Leader-Follower Group Commit · ARIES-lite"]
        PAGER["Positional Pager + AEAD (ChaCha20-Poly1305)<br/>A/B Meta Page (Page 0) · Doublewrite Buffer (.dtdwb)"]
    end

    RUST & FFI & PGW & CLI --> SQL
    SQL --> JOIN & MVCC & JSONFTS
    JOIN & MVCC & JSONFTS --> BTREE
    BTREE --> POOL
    MVCC --> WAL
    POOL --> PAGER
    WAL -->|"SSE4.2 CRC32C + fsync"| DISK[(".dtdb · .dtwal · .dtdwb · .lock")]
    PAGER -->|"Atomic Doublewrite + A/B Meta"| DISK
```

### Why It's Fast
- **4-Byte Big-Endian Key Prefix Hints:** Slotted 16 KB B+Tree pages store inline key hints inside the directory, eliminating >95% of tuple payload cache misses during binary search.
- **Schema-Aware Row Layout & Umbra-Style German Strings:** `O(1)` fixed-offset column access without scanning preceding columns; strings `≤ 12B` live inline with zero pointer chases.
- **Leader-Follower Group Commit WAL:** Concurrent durable commits merge into a single sequential write + `fsync` (e.g., 800 durable transactions merged into ~211 `fsync` calls, delivering **5.5×–5.8×** higher concurrent commit throughput than SQLite WAL).
- **Key-Interned Binary JSON (`DJB`) + GIN:** Object keys are interned once into a durable dictionary (`KeyId`), enabling integer binary search on nested paths and compact storage (**16.8% smaller than SQLite JSONB**).
- **Bloom-Filtered Hash Join:** Selective build-side Bloom filters prune non-matching probe rows before hash table probing, giving **4.7×–6.5×** faster multi-table SQL JOINs.

---

## 🛡️ Data Integrity & Power-Loss Durability

DovetailDB is hardened against unexpected power loss, OS crashes (`SIGKILL`), concurrent process corruption, and silent disk bit-rot:

1. **Double-Buffered A/B Meta Page (Page 0):** Page 0 is split into two independent **8 KB Slot A / Slot B** regions with monotonic `meta_gen` counters and independent hardware **CRC32C** checksums. A power cut mid-write to the active slot seamlessly falls back to the surviving generation on reopen.
2. **InnoDB-Style Doublewrite Buffer (`.dtdwb`):** Before writing dirty 16 KB pages to `.dtdb`, `BufferPool::flush_all()` and dirty evictions write complete checksummed (and AEAD-encrypted) page images + a `DWB_DONE` footer to `.dtdwb` and `fsync` it. On reopen, any torn 16 KB page in `.dtdb` is automatically healed from `.dtdwb`.
3. **NO-STEAL Uncommitted Page Protection:** Active `Connection` / `Transaction` write epochs prevent uncommitted dirty frames from ever being evicted or flushed to `.dtdb` before `COMMIT` — eliminating ghost rows and lost pre-images on sudden crashes.
4. **Atomic Checkpoint Barrier (`checkpoint_gate`) & Durable DDL:** Eliminates races between `flush_all()` and WAL truncation while ensuring every catalog/DDL mutation is durably `fsync`-ed.
5. **Authenticated Encryption at Rest (ChaCha20-Poly1305 AEAD):** Optional zero-dependency RFC 8439 encryption protects every `.dtdb` page and `.dtwal` record — rejecting wrong keys, page-relocation attacks, and 1-bit tampering with zero plaintext leakage. Temporary files of encrypted databases are encrypted too, with keys that are only in memory.
6. **Live Structural Audit (`PRAGMA integrity_check`):** Re-reads clean pages directly from disk (bypassing warm RAM cache) to verify Page 0, catalog, B+Tree key ordering, leaf sibling chains, overflow chains, row encodings, and all secondary indexes.

Verified by our deterministic crash-fuzz oracle and destructive test suite in [`crash_fuzz_and_security.rs`](crates/dovetail-db/tests/crash_fuzz_and_security.rs) (torn meta slots, torn 16 KB data pages, `SIGKILL` mid-transaction, silent 1-bit disk flips, torn WAL tails, and OS file locking).

---

## 🚀 Quickstart

### 1. Rust (Embedded)

```rust
use std::sync::Arc;
use dovetail_db::{Connection, Database, DatabaseOptions};

fn main() -> dovetail_common::Result<()> {
    let db = Arc::new(Database::open("app.dtdb", DatabaseOptions::default())?);

    // Multi-statement SQL batch with JSONB, DECIMAL, FTS & Indexes
    db.execute_sql("
        CREATE TABLE articles (
            id SERIAL PRIMARY KEY,
            title TEXT NOT NULL,
            price DECIMAL(10, 2) NOT NULL,
            meta JSONB NOT NULL,
            body TEXT NOT NULL
        );
        CREATE INDEX idx_meta_gin ON articles USING GIN (meta);
        CREATE INDEX idx_body_fts ON articles USING FTS (body);
    ")?;

    // Explicit MVCC transaction with SAVEPOINT
    let mut conn = Connection::new(db.clone());
    conn.execute_sql("
        BEGIN;
        INSERT INTO articles (title, price, meta, body)
        VALUES ('DovetailDB', 49.90, '{\"tags\":[\"rust\",\"db\"],\"tier\":\"pro\"}',
                'High performance embedded database with WAL group commit and BM25 search');
        COMMIT;
    ")?;

    // Hybrid JSONB @> + Full-Text BM25 ranked query
    let res = db.execute_sql("
        SELECT title, price, meta ->> 'tier' AS tier,
               fts_rank(body, 'wal group commit') AS score
        FROM articles
        WHERE meta @> '{\"tier\":\"pro\"}' AND fts_match(body, 'wal group commit')
        ORDER BY score DESC
    ")?;
    println!("{:?}", res.rows);

    // Online hot snapshot backup + live structural integrity check
    db.execute_sql("VACUUM INTO 'app_backup.dtdb'")?;
    assert_eq!(db.execute_sql("PRAGMA integrity_check")?.rows[0][0].to_string(), "ok");
    Ok(())
}
```

### 2. PostgreSQL Wire Protocol v3.0 — Experimental (DBeaver, DataGrip, `psql`, `psycopg`, `pg`)

Launch the built-in zero-dependency PostgreSQL wire adapter against any `.dtdb` file:

```powershell
cargo run --release -p dovetail-pgwire -- app.dtdb --host 127.0.0.1 --port 5432
```

Then connect with standard PostgreSQL tools & drivers:

```bash
psql "host=127.0.0.1 port=5432 dbname=dovetail user=postgres"
```

### 3. Python (`bindings/python/dovetaildb.py` — Zero Dependencies)

```python
from bindings.python.dovetaildb import Database

with Database("app.dtdb") as db:
    db.execute("CREATE TABLE users (id BIGINT PRIMARY KEY, doc JSONB)")
    db.execute("INSERT INTO users VALUES (1, '{\"city\":\"Istanbul\",\"vip\":true}')")
    rows = db.query("SELECT id, doc ->> 'city' FROM users WHERE doc @> '{\"vip\":true}'")
    print(rows)  # [(1, 'Istanbul')]
```

### 4. Node.js (`bindings/nodejs` — Native N-API v8)

```js
import { Database } from "./bindings/nodejs/index.mjs";

const db = Database.open("app.dtdb");
db.execute("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT)");
db.execute("INSERT INTO notes VALUES (1, 'Zero-dependency Rust RDBMS')");
console.log(db.query("SELECT * FROM notes"));
db.close();
```

### 5. Native C-ABI (`include/dovetail.h`)

```c
#include "dovetail.h"

dt_db* db = dt_open("app.dtdb");
dt_exec(db, "CREATE TABLE kv (k BIGINT PRIMARY KEY, v TEXT)");
dt_exec(db, "INSERT INTO kv VALUES (1, 'hello from C')");
dt_close(db);
```

---

## 📦 Workspace Layout

| Crate / Directory | Responsibility |
| :--- | :--- |
| [`crates/dovetail-common`](crates/dovetail-common) | Core types (`Value`, `Decimal`, `Date`, `Time`, `Uuid`), `TableSchema` O(1) layout, `GermanHeader`, hardware SSE4.2 CRC32C, RFC 8439 ChaCha20-Poly1305 AEAD, fast LZ block codec |
| [`crates/dovetail-storage`](crates/dovetail-storage) | 16 KB positional-I/O `Pager` (A/B Meta Page, `.dtdwb` Doublewrite Buffer, AEAD), OS `FileLock`, NO-STEAL S3-FIFO `BufferPool`, LZ `Overflow`, `RowView`, Hinted `BTree` + integrity verifier |
| [`crates/dovetail-wal`](crates/dovetail-wal) | Pre-allocated physiological WAL (with optional AEAD), Leader-Follower Group Commit, ARIES-lite recovery |
| [`crates/dovetail-txn`](crates/dovetail-txn) | MVCC snapshots, 64-shard `RowLockManager`, HyPer-style `VersionStore` & watermark GC |
| [`crates/dovetail-json`](crates/dovetail-json) | Compact `DJB` v2 binary JSON codec, `JsonKeyDict`, full PostgreSQL JSONB operators & GIN tokenizer |
| [`crates/dovetail-sql`](crates/dovetail-sql) | Zero-dependency SQL lexer, AST, statement splitter, and recursive-descent parser |
| [`crates/dovetail-query`](crates/dovetail-query) | Typed analyzer, optimizer, executor and SQL functions ([design](docs/SQL_CORE.md)) |
| [`crates/dovetail-db`](crates/dovetail-db) | Embedded `Database`, `Connection`, `Transaction`, SQL planner/executor, Bloom Hash Join, Secondary/GIN/FTS indexes, `VACUUM INTO`, crash-fuzz & security test suite |
| [`crates/dovetail-ffi`](crates/dovetail-ffi) | Native C-ABI shared/static library + [`include/dovetail.h`](include/dovetail.h) |
| [`crates/dovetail-pgwire`](crates/dovetail-pgwire) | Zero-dependency PostgreSQL Wire Protocol v3.0 TCP server (`Simple` + `Extended` queries, `pg_catalog`, `md5`/cleartext auth) |
| [`cli/dovetail-cli`](cli/dovetail-cli) | Interactive SQL REPL CLI |
| [`bindings/python`](bindings/python) | Zero-dependency `ctypes` Python binding + test suite |
| [`bindings/nodejs`](bindings/nodejs) | Zero-dependency native Node-API v8 addon + ESM wrapper + test suite |

---

## 🧪 Build, Test & Benchmarks

```powershell
# Run full workspace unit, integration, differential SQLite fuzzer, crash-fuzz & AEAD tests (137/137)
cargo test --workspace

# Build optimized release binaries (dovetail_ffi, dovetail-cli, dovetail-pgwire)
cargo build --release --workspace

# Run Python & Node.js binding test suites
python bindings/python/test_dovetaildb.py
node bindings/nodejs/test.mjs

# Run the complete 32-scenario standardized benchmark harness (Linux x64 & Windows x64)
cargo run --release -p dovetail-db --example bench_harness -- --suite all --rounds 3

# Start interactive CLI or experimental PostgreSQL Wire server
cargo run --release -p dovetail-cli -- mydata.dtdb
cargo run --release -p dovetail-pgwire -- mydata.dtdb --port 5432
```
