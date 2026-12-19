<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/banner-light.png">
  <img alt="DovetailDB — Zero-Dependency Embedded RDBMS in Rust" src="docs/assets/banner-light.png" width="100%">
</picture>

<br/>

[![CI](https://img.shields.io/github/actions/workflow/status/selfishloop/dovetaildb/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=white&label=CI)](https://github.com/selfishloop/dovetaildb/actions/workflows/ci.yml)
[![Language: Rust](https://img.shields.io/badge/Rust-Zero_Dependencies-0A2240?style=for-the-badge&logo=rust&logoColor=white)](Cargo.toml)
[![Tests: 47/47 Passing](https://img.shields.io/badge/Tests-47%2F47_Passing-10B981?style=for-the-badge)](#build-test--benchmarks)
[![C-ABI](https://img.shields.io/badge/C--ABI-dovetail.h%20%7C%20Python%20%7C%20Node.js-0066CC?style=for-the-badge)](include/dovetail.h)
[![PG Wire v3](https://img.shields.io/badge/PostgreSQL_Wire-v3.0_Compatible-0099E5?style=for-the-badge&logo=postgresql&logoColor=white)](crates/dovetail-pgwire)
[![Encryption](https://img.shields.io/badge/AEAD-ChaCha20--Poly1305-F7941D?style=for-the-badge)](#data-integrity--power-loss-durability)

**A modern, zero-external-dependency embedded RDBMS written in Rust** — engineered from scratch with a 16 KB Hinted B+Tree, Group-Commit Physiological WAL, MVCC Snapshot Isolation, Native Binary JSONB (`DJB`) + GIN, Okapi BM25 Full-Text Search, InnoDB-style Doublewrite Buffer, ChaCha20-Poly1305 AEAD encryption, native C-ABI, and a built-in PostgreSQL Wire Protocol v3.0 adapter.

[Benchmarks](#-benchmarks-vs-sqlite-3491-wal) · [Architecture](#-architecture) · [Power-Loss Durability](#-data-integrity--power-loss-durability) · [Quickstart](#-quickstart) · [Full Benchmark Report](docs/BENCHMARKS.md)

</div>

---

## ⚡ Benchmarks vs SQLite 3.49.1 (WAL)

All benchmarks are **apples-to-apples Release builds** against native C **SQLite 3.49.1 (WAL mode)** with identical **64 MiB** cache/buffer budgets and verified exact query result equivalence on every run.

<p align="center">
  <img src="docs/assets/bench_speedup_overview.png" alt="DovetailDB vs SQLite 3.49.1 Speedup Overview" width="100%">
</p>

### Headline Comparison

| Workload Category | Benchmark | DovetailDB | SQLite 3.49.1 (WAL) | Speedup |
| :--- | :--- | ---: | ---: | ---: |
| **Core OLTP & WAL** | Bulk Insert 100K rows (`WAL + NORMAL`) | **37.38 ms** | 115.03 ms | **3.08× faster** |
| **Core OLTP & WAL** | 50K Random PK Point Lookups | **24.16 ms** | 169.35 ms | **7.01× faster** |
| **Core OLTP & WAL** | 100K Full Scan + Filter + `SUM` | **2.55 ms** | 4.52 ms | **1.78× faster** |
| **Core OLTP & WAL** | 8-Thread 800 Durable Commits (`WAL + FULL`) | **112.75 ms** | 620.01 ms | **5.50× faster** |
| **ACID Transactions** | 8-Thread Durable Transfers (`400× FULL`) | **64.80 ms** *(6,172 tx/s)* | 375.41 ms *(1,065 tx/s)* | **5.79× faster** |
| **ACID Transactions** | Mixed MVCC (`4 Readers + 4 FULL Writers`) | **63.67 ms** *(5,026 tx/s)* | 197.28 ms *(1,622 tx/s)* | **3.10× faster** |
| **ACID Transactions** | Full `ROLLBACK` (`20 × 500` rows undone) | **3.02 ms** *(3.31M op/s)* | 7.79 ms *(1.28M op/s)* | **2.58× faster** |
| **Native JSONB (`DJB`)** | Unindexed Nested Path Scan (vs SQLite `TEXT` / `JSONB`) | **2.33 ms** | 29.23 ms / 10.53 ms | **12.54× / 4.52×** |
| **Native JSONB (`DJB`)** | Indexed Path Expression Lookup (`city = 'Trabzon'`) | **0.04 ms** | 0.32 ms | **7.64× faster** |
| **Native JSONB (`DJB`)** | Deep `@>` Containment (`GIN` Index vs SQLite) | **0.47 ms** | 11.29 ms | **24.16× faster** |
| **SQL JOIN Engine** | 3-Table `INNER JOIN` + `GROUP BY` + `ORDER BY` | **4.24 ms** | 20.10 ms | **4.74× faster** |
| **SQL JOIN Engine** | Selective 2-Table JOIN (Bloom Filter Pushdown) | **1.76 ms** | 11.41 ms | **6.49× faster** |
| **Full-Text Search** | Build 50K Index / Exact Phrase (`"group commit"`) | **166.99 ms / 0.02 ms** | 203.19 ms / 0.12 ms | **1.22× / 6.66×** |
| **Full-Text Search** | Top-20 Okapi BM25 Ranked (`Direct` / `SQL`) | **0.05 ms / 0.06 ms** | 1.54 ms / 1.54 ms | **30.67× / 27.62×** |
| **Disk & RAM Footprint** | Tiny DB Live RSS (`100 rows`) / 50K FTS Live RSS | **4.78 MiB / 18.14 MiB** | 5.22 MiB / 18.88 MiB | **Lower RAM** |
| **Disk & RAM Footprint** | 5K × 2 KiB / 1K × 16 KiB Docs (Inline LZ) | **848 KiB / 336 KiB** | 9.80 MiB / 15.64 MiB | **11.8× / 47.7× smaller** |

<details>
<summary><b>📊 View Detailed Latency, RAM & Disk Footprint Charts</b></summary>
<br/>
<p align="center">
  <img src="docs/assets/bench_oltp_txn.png" alt="OLTP and ACID Transactions Latency Comparison" width="100%">
</p>
<p align="center">
  <img src="docs/assets/bench_json_sql_fts.png" alt="JSONB, SQL JOINs and FTS5 Latency Comparison" width="100%">
</p>
<p align="center">
  <img src="docs/assets/bench_footprint.png" alt="Isolated-Process RAM and On-Disk Footprint Comparison" width="100%">
</p>
</details>

> 📄 See the complete reproducible tables, storage footprint analysis (`DJB` is **31.8% smaller than Raw JSON** and **16.8% smaller than SQLite JSONB**), and methodology in **[docs/BENCHMARKS.md](docs/BENCHMARKS.md)**.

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
| **PostgreSQL Wire Protocol v3.0** (`psql`, DBeaver, DataGrip, `psycopg`, `pg`) | ✅ *(built-in)* | ❌ | ✅ |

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
        MVCC["MVCC Snapshot Isolation<br/>64-Shard RowLockManager · VersionStore GC"]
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
5. **Authenticated Encryption at Rest (ChaCha20-Poly1305 AEAD):** Optional zero-dependency RFC 8439 encryption protects every `.dtdb` page and `.dtwal` record — rejecting wrong keys, page-relocation attacks, and 1-bit tampering with zero plaintext leakage.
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
        WHERE meta @> '{\"tier\":\"pro\"}' AND body @@ 'wal group commit'
        ORDER BY score DESC
    ")?;
    println!("{:?}", res.rows);

    // Online hot snapshot backup + live structural integrity check
    db.execute_sql("VACUUM INTO 'app_backup.dtdb'")?;
    assert_eq!(db.execute_sql("PRAGMA integrity_check")?.rows[0][0].to_string(), "ok");
    Ok(())
}
```

### 2. PostgreSQL Wire Protocol v3.0 (DBeaver, DataGrip, `psql`, `psycopg`, `pg`)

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
| [`crates/dovetail-txn`](crates/dovetail-txn) | MVCC Snapshot Isolation, 64-shard `RowLockManager`, HyPer-style `VersionStore` & watermark GC |
| [`crates/dovetail-json`](crates/dovetail-json) | Compact `DJB` v2 binary JSON codec, `JsonKeyDict`, full PostgreSQL JSONB operators & GIN tokenizer |
| [`crates/dovetail-sql`](crates/dovetail-sql) | Zero-dependency SQL lexer, AST, statement splitter, and recursive-descent parser |
| [`crates/dovetail-db`](crates/dovetail-db) | Embedded `Database`, `Connection`, `Transaction`, SQL planner/executor, Bloom Hash Join, Secondary/GIN/FTS indexes, `VACUUM INTO`, crash-fuzz & security test suite |
| [`crates/dovetail-ffi`](crates/dovetail-ffi) | Native C-ABI shared/static library + [`include/dovetail.h`](include/dovetail.h) |
| [`crates/dovetail-pgwire`](crates/dovetail-pgwire) | Zero-dependency PostgreSQL Wire Protocol v3.0 TCP server (`Simple` + `Extended` queries, `pg_catalog`, `md5`/cleartext auth) |
| [`cli/dovetail-cli`](cli/dovetail-cli) | Interactive SQL REPL CLI |
| [`bindings/python`](bindings/python) | Zero-dependency `ctypes` Python binding + test suite |
| [`bindings/nodejs`](bindings/nodejs) | Zero-dependency native Node-API v8 addon + ESM wrapper + test suite |

---

## 🧪 Build, Test & Benchmarks

```powershell
# Run full workspace unit, integration, crash-fuzz, AEAD & PG Wire tests (47/47)
cargo test --workspace

# Build optimized release binaries (dovetail_ffi.dll, dovetail-cli, dovetail-pgwire)
cargo build --release --workspace

# Run Python & Node.js binding test suites
python bindings/python/test_dovetaildb.py
node bindings/nodejs/test.mjs

# Reproduce all 5 head-to-head SQLite 3.49.1 benchmarks
cargo run --release -p dovetail-db --example bench_vs_sqlite
cargo run --release -p dovetail-db --example bench_txn_vs_sqlite
cargo run --release -p dovetail-db --example bench_mvcc_json_vs_sqlite
cargo run --release -p dovetail-db --example bench_sql_joins_vs_sqlite
cargo run --release -p dovetail-db --example bench_fts_vs_sqlite
cargo run --release -p dovetail-db --example bench_footprint_vs_sqlite

# Start interactive CLI or PostgreSQL Wire server
cargo run --release -p dovetail-cli -- mydata.dtdb
cargo run --release -p dovetail-pgwire -- mydata.dtdb --port 5432
```
