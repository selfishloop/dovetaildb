<div align="center">

<img alt="DovetailDB: an embedded SQL database written in Rust, with PostgreSQL's dialect, one file and no dependencies" src="docs/assets/readme/hero.svg" width="100%">

<br/>

[![CI](https://img.shields.io/github/actions/workflow/status/selfishloop/dovetaildb/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=white&label=CI)](https://github.com/selfishloop/dovetaildb/actions/workflows/ci.yml)
[![Release: v0.2.0](https://img.shields.io/badge/Release-v0.2.0-F7941D?style=for-the-badge)](https://github.com/selfishloop/dovetaildb/releases)
[![Language: Rust](https://img.shields.io/badge/Rust-Zero_Dependencies-0A2240?style=for-the-badge&logo=rust&logoColor=white)](Cargo.toml)
[![Tests: 444 Passing](https://img.shields.io/badge/Tests-444_Passing-10B981?style=for-the-badge)](#-build-test--benchmarks)
[![C-ABI](https://img.shields.io/badge/C--ABI-dovetail.h%20%7C%20Python%20%7C%20Node.js%20%7C%20C%23-0066CC?style=for-the-badge)](include/dovetail.h)
[![PG Wire v3](https://img.shields.io/badge/PostgreSQL_Wire-v3.0-0099E5?style=for-the-badge&logo=postgresql&logoColor=white)](crates/dovetail-pgwire)
[![Encryption](https://img.shields.io/badge/AEAD-ChaCha20--Poly1305-F7941D?style=for-the-badge)](#-data-integrity--power-loss-durability)

**A modern, zero-external-dependency embedded RDBMS written in Rust** — engineered from scratch with a 16 KB Hinted B+Tree (`KEY8`/`KEY17` prefix-compressed leaves & compact rows), Group-Commit Physiological WAL, MVCC with PostgreSQL's isolation levels, Scan-Resistant S3-FIFO Buffer Pool, K-Way External Merge-Sort Spill, Native Binary JSONB (`DJB`) + Bucketed GIN, Okapi BM25 Full-Text Search, Persistent Doublewrite Buffer (`.dtdwb`), ChaCha20-Poly1305 AEAD encryption, native C-ABI, and a server for the PostgreSQL Wire Protocol v3.0.

[Benchmarks](#-v020-at-a-glance) · [Architecture](#-architecture) · [Power-Loss Durability](#-data-integrity--power-loss-durability) · [Quickstart](#-quickstart) · [All measurements (Linux & Windows)](docs/validation/V0_2_0_COMPARISON.md)

</div>

> **Note (`v0.2.0`):** Read this before you upgrade:
>
> - Back up the database. Files of `beta.4` need no conversion. Files of `beta.1` to `beta.3` are upgraded when they are opened, and older versions cannot open them afterwards. Files of `v0.1.x` cannot be used.
> - From `beta.1` to `beta.3`: run `REINDEX TABLE` to get the faster indexes, and read the notes of [beta 3](docs/releases/v0.2.0-beta.3.md) and [beta 4](docs/releases/v0.2.0-beta.4.md) too.
> - The server now waits for locks without a limit, as PostgreSQL does. `lock_timeout` sets one.
> - All changes: [release notes](docs/releases/v0.2.0.md). Open limits: [KNOWN_LIMITATIONS.md](docs/validation/KNOWN_LIMITATIONS.md).

---

## ⚡ `v0.2.0` at a glance

Medians on cloud machines with 4 vCPUs and 1M rows. Linux and Windows ran on different machines, so compare only within a system. The Linux machine is slower than the one used for `beta.4`, so do not compare with its figures. This is a selection, [all measurements](docs/validation/V0_2_0_COMPARISON.md) are on their own page.

**Server, against PostgreSQL 18** (on Windows with `fdatasync`, which makes a commit as durable as ours)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/server-dark.svg">
  <img alt="Bars: DovetailDB against PostgreSQL 18 on Linux, the figures of the next table" src="docs/assets/readme/server-light.svg" width="920">
</picture>

| Work | Linux: DovetailDB | PostgreSQL | Windows: DovetailDB | PostgreSQL |
| :--- | ---: | ---: | ---: | ---: |
| Reads by key, 32 connections, per second | **106,131** | 42,693 | **112,445** | 73,127 |
| Updates, 32 connections, per second | **32,417** | 19,064 | **12,762** | 8,988 |
| Transactions, 32 connections, per second | **17,273** | 8,109 | **8,973** | 8,379 |
| Join of 3 tables | **206 ms** | 295 ms | **171 ms** | 304 ms |
| `EXISTS` | **8.8 ms** | 9.7 ms | **10.6 ms** | 11.8 ms |
| Peak RAM | **72 MiB** | 200 MiB | **64 MiB** | 259 MiB |
| Disk | **36 MiB** | 106 MiB | **36 MiB** | 106 MiB |

**Embedded, against SQLite (WAL)**

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/embedded-dark.svg">
  <img alt="Bars: DovetailDB against SQLite on Linux, the figures of the next table" src="docs/assets/readme/embedded-light.svg" width="920">
</picture>

| Work | Linux: DovetailDB | SQLite | Windows: DovetailDB | SQLite |
| :--- | ---: | ---: | ---: | ---: |
| Reads by key, per second | **1,431,402** | 338,344 | **1,695,740** | 333,142 |
| Durable writes, 8 connections, per second | **15,215** | 2,088 | **4,643** | 324 |
| Join of 3 tables | **205 ms** | 1,064 ms | **168 ms** | 708 ms |
| Load | **951 ms** | 1,111 ms | **1,054 ms** | 1,770 ms |
| Update of all rows | **27 ms** | 33 ms | **37 ms** | 128 ms |
| Insert 100K rows with a foreign key | **60 ms** | 101 ms | **57 ms** | 114 ms |
| Delete 50K rows with `CASCADE` | **128 ms** | 181 ms | **123 ms** | 287 ms |
| Peak RAM, main part of the work | **81 MB** | 85 MB | **78 MB** | 91 MB |

In our 32 embedded scenarios, DovetailDB is at least as fast as SQLite (within 2 %) in 28 on Linux and 27 on Windows.

All scenarios with settings and raw data: [V0_2_0_COMPARISON.md](docs/validation/V0_2_0_COMPARISON.md). [BENCHMARKS.md](docs/BENCHMARKS.md) is the report of `v0.2.0-beta.1`.

---

## 🆚 Feature Comparison: DovetailDB vs SQLite vs PostgreSQL

| Capability | DovetailDB | SQLite 3.49 | PostgreSQL |
| :--- | :---: | :---: | :---: |
| Embedded single-process zero-setup deployment | ✅ | ✅ | ❌ *(server)* |
| **Zero external dependencies** (pure Rust core) | ✅ | ✅ *(C)* | ❌ |
| Concurrent multi-writer MVCC + Group Commit WAL | ✅ *(64-shard locks)* | ❌ *(single writer)* | ✅ |
| PostgreSQL JSONB operators (`->`, `->>`, `@>`, `<@`, `?`, `?\|`, `?&`, `#>>`, `\|\|`, `-`) | ✅ | ⚠️ *(partial)* | ✅ |
| GIN Inverted JSONB Index + JSON Path Expression Index | ✅ | ⚠️ *(expr only)* | ✅ |
| Full-text search with BM25 ranking | ✅ | ✅ *(FTS5)* | ❌ *(extension)* |
| Full-text search with `tsvector`, English and Turkish | ✅ | ❌ | ✅ |
| Native `NUMERIC`, `INTERVAL`, enumerations, `UUID`, `DATE`, `TIME`, `ARRAY` + `UNNEST` | ✅ | ❌ *(dynamic affinity)* | ✅ |
| `MERGE`, `SELECT ... FOR UPDATE`, `READ COMMITTED` to `SERIALIZABLE` | ✅ | ❌ | ✅ |
| Stored functions, roles, row-level security | ❌ | ❌ | ✅ |
| Double-buffered A/B Meta Page + InnoDB-style Doublewrite Buffer (`.dtdwb`) | ✅ | ⚠️ *(journal/WAL)* | ✅ *(FPW)* |
| Built-in **ChaCha20-Poly1305 AEAD** encryption at rest (pages + WAL) | ✅ *(free, built-in)* | 💰 *(paid SEE)* | ⚠️ *(ext/FS)* |
| `PRAGMA integrity_check` / `VACUUM INTO` online hot backup | ✅ | ✅ | ⚠️ *(pg_basebackup)* |
| Native C-ABI + C# + Python + Node.js bindings | ✅ | ✅ | ✅ *(libpq)* |
| **PostgreSQL Wire Protocol v3.0** (`psql`, Npgsql, JDBC, pgx, `psycopg`, `pg`, Prisma) | ✅ *(no TLS yet)* | ❌ | ✅ |

---

## 🏛️ Architecture

DovetailDB is organized as a modular Rust workspace with **zero third-party crate dependencies**, keeping compile times fast, binary footprints tiny, and every byte on disk fully auditable.

```mermaid
flowchart TB
    subgraph Clients["Client Interfaces & Protocols"]
        RUST["Rust Embedded API<br/>(Database / Connection / Transaction)"]
        FFI["Native C-ABI (dovetail_ffi.dll/.so)<br/>Python · Node.js N-API · C/C++"]
        PGW["PostgreSQL Wire v3.0<br/>(dovetail-pgwire · psql · drivers)"]
        CLI["Interactive SQL REPL<br/>(dovetail-cli)"]
    end

    subgraph Query["Query & Transaction Engine (dovetail-sql · dovetail-query · dovetail-db · dovetail-txn)"]
        SQL["Zero-Dep SQL Parser, Typed Analyzer & Executor<br/>CTEs · Windows · UPSERT · Triggers · Views"]
        JOIN["Hash Joins · Index Lookups<br/>Parallel Scans · Temporary Files for Large Queries"]
        MVCC["MVCC: Read Committed · Repeatable Read · Serializable<br/>64-Shard RowLockManager · VersionStore GC"]
        JSONFTS["Native Binary JSON (DJB + GIN)<br/>& Full-Text Search (tsvector · BM25)"]
    end

    subgraph Storage["Crash-Safe Storage & WAL (dovetail-storage · dovetail-wal)"]
        BTREE["16 KB Hinted B+Tree<br/>4B Prefix Hints · LZ Overflow · Narrow Rows"]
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

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/commits-dark.svg">
  <img alt="Commits of eight connections that arrive together share one write to the log and one sync of the disk" src="docs/assets/readme/commits-light.svg" width="920">
</picture>

- **4-Byte Big-Endian Key Prefix Hints:** Slotted 16 KB B+Tree pages store key hints inside the directory, so a binary search rarely has to look at the rows.
- **Narrow Rows:** Every number takes only as many bytes as it needs, which saves 28 % of the disk space of the earlier format in our 1M row test.
- **Leader-Follower Group Commit WAL:** Commits that arrive at the same time share one write and one sync. With 8 connections this gives about 7 times as many durable writes as SQLite on Linux.
- **Checkpoints in the Background:** Commits do not wait until changed pages are written. The longest commit in a test with random updates of 500,000 rows fell from 900 to 47 ms.
- **Short Ways for Simple Statements:** A query for one row by its key reads it directly, and large tables are scanned with several threads. A short way is only taken if the plan proves that the answer is the same.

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

### 2. PostgreSQL Wire Protocol v3.0 (`psql`, Npgsql, JDBC, pgx, `psycopg`, `pg`)

Launch the built-in zero-dependency PostgreSQL wire adapter against any `.dtdb` file:

```powershell
cargo run --release -p dovetail-pgwire -- app.dtdb --host 127.0.0.1 --port 5432
```

Then connect with standard PostgreSQL tools & drivers:

```bash
psql "host=127.0.0.1 port=5432 dbname=dovetail user=postgres"
```

Nine drivers were compared with PostgreSQL 18, among them Npgsql (C#), pgx (Go), JDBC, `pg` and psycopg: [results](docs/validation/V0_2_0_COMPARISON.md#correctness). There is no TLS, and a password is sent as plain text, so keep the server on the local machine or behind a tunnel.

`--cache-size 256MB` gives the server more memory for pages of each database (default 128MB). With `--checkpoint-size 256MB` it writes changes to the database file less often (default 64MB), but the log becomes larger and a start after a crash takes longer. While a transaction stays open, the server keeps the old versions of rows that others change: up to 64MB of them in memory (`--old-rows-size`) and the rest in temporary files next to the database.

### 3. Python (`bindings/python/dovetaildb.py` — Zero Dependencies)

```python
from bindings.python import dovetaildb

with dovetaildb.open("app.dtdb") as db:
    db.exec("CREATE TABLE users (id BIGINT PRIMARY KEY, doc JSONB)")
    db.exec("INSERT INTO users VALUES (1, '{\"city\":\"Istanbul\",\"vip\":true}')")
    rows = db.query("SELECT id, doc ->> 'city' FROM users WHERE doc @> '{\"vip\":true}'")
    print(rows.rows)  # [(1, 'Istanbul')]
```

### 4. Node.js (`bindings/nodejs` — Native N-API v8)

```js
import { open } from "./bindings/nodejs/index.mjs";

const db = open("app.dtdb");
db.exec("CREATE TABLE notes (id BIGINT PRIMARY KEY, body TEXT)");
db.exec("INSERT INTO notes VALUES (1, 'Zero-dependency Rust RDBMS')");
console.log(db.query("SELECT * FROM notes").objects());
db.close();
```

### 5. C# (`bindings/csharp/DovetailDB` — ADO.NET, .NET 8 or newer, no packages)

```csharp
using DovetailDB;

using var db = new DovetailConnection("Data Source=app.dtdb");
db.Open();
using var command = db.CreateCommand();
command.CommandText = "SELECT id, total FROM orders WHERE customer = @name AND created >= @day";
command.Parameters.AddWithValue("name", "Istanbul");
command.Parameters.AddWithValue("day", new DateOnly(2026, 12, 1));
using var reader = command.ExecuteReader();
while (reader.Read()) Console.WriteLine($"{reader.GetInt64(0)} {reader.GetDecimal(1)}");
```

Put `dovetail_ffi.dll` or `libdovetail_ffi.so` next to the program, or its path into `DOVETAIL_LIB_PATH`. Give every thread a connection of its own; those to the same file share it. The file stays open for the next connection until the program ends or calls `DovetailConnection.ClearAllPools()`; with `Pooling=False` in the connection string the last connection closes it. `DovetailException.SqlState` has PostgreSQL's codes. `Cancel()` from another thread, a `CancellationToken` or `CommandTimeout` (no limit unless it is set) end a slow statement.

### 6. Native C-ABI (`include/dovetail.h`)

```c
#include "dovetail.h"

dt_db *db, *second;
if (dt_open("app.dtdb", &db) != DT_OK) { puts(dt_last_error(NULL)); return 1; }
dt_exec(db, "CREATE TABLE kv (k BIGINT PRIMARY KEY, v TEXT)", NULL);
dt_connect(db, &second); /* another connection, for example for another thread */
if (dt_exec(second, "INSERT INTO kv VALUES (1, 'hello from C')", NULL) != DT_OK)
    printf("%s: %s\n", dt_last_sqlstate(second), dt_last_error(second));
dt_close(second);
dt_close(db);
```

---

## 📦 Workspace Layout

| Crate / Directory | Responsibility |
| :--- | :--- |
| [`crates/dovetail-common`](crates/dovetail-common) | Core types (`Value`, `Decimal`, `Date`, `Time`, `Uuid`), `TableSchema` O(1) layout, hardware SSE4.2 CRC32C, RFC 8439 ChaCha20-Poly1305 AEAD, fast LZ block codec |
| [`crates/dovetail-storage`](crates/dovetail-storage) | 16 KB positional-I/O `Pager` (A/B Meta Page, `.dtdwb` Doublewrite Buffer, AEAD), OS `FileLock`, NO-STEAL S3-FIFO `BufferPool`, LZ `Overflow`, `RowView`, Hinted `BTree` + integrity verifier |
| [`crates/dovetail-wal`](crates/dovetail-wal) | Pre-allocated physiological WAL (with optional AEAD), Leader-Follower Group Commit, ARIES-lite recovery |
| [`crates/dovetail-txn`](crates/dovetail-txn) | MVCC snapshots, 64-shard `RowLockManager`, HyPer-style `VersionStore` & watermark GC |
| [`crates/dovetail-json`](crates/dovetail-json) | Compact `DJB` v2 binary JSON codec, `JsonKeyDict`, full PostgreSQL JSONB operators & GIN tokenizer |
| [`crates/dovetail-sql`](crates/dovetail-sql) | Zero-dependency SQL lexer, AST, statement splitter, and recursive-descent parser |
| [`crates/dovetail-query`](crates/dovetail-query) | Typed analyzer, optimizer, executor and SQL functions ([design](docs/SQL_CORE.md)) |
| [`crates/dovetail-db`](crates/dovetail-db) | Embedded `Database`, `Connection`, `Transaction`, Secondary/GIN/FTS indexes, `VACUUM INTO`, crash-fuzz & security test suite |
| [`crates/dovetail-ffi`](crates/dovetail-ffi) | Native C-ABI shared/static library + [`include/dovetail.h`](include/dovetail.h) |
| [`crates/dovetail-pgwire`](crates/dovetail-pgwire) | Zero-dependency PostgreSQL Wire Protocol v3.0 TCP server (`Simple` + `Extended` queries, `pg_catalog`, cleartext password) |
| [`cli/dovetail-cli`](cli/dovetail-cli) | Interactive SQL REPL CLI |
| [`bindings/python`](bindings/python) | Zero-dependency `ctypes` Python binding + test suite |
| [`bindings/nodejs`](bindings/nodejs) | Zero-dependency native Node-API v8 addon + ESM wrapper + test suite |
| [`bindings/csharp`](bindings/csharp) | ADO.NET library for .NET 8 and newer, without packages, + test suite |

---

## 🧪 Build, Test & Benchmarks

```powershell
# Run full workspace unit, integration, differential SQLite fuzzer, crash-fuzz & AEAD tests
cargo test --workspace

# Build optimized release binaries (dovetail_ffi, dovetail-cli, dovetail-pgwire)
cargo build --release --workspace

# Run Python & Node.js binding test suites
python bindings/python/test_dovetaildb.py
node bindings/nodejs/test.mjs
dotnet run -c Release --project bindings/csharp/Test

# Run the complete 32-scenario standardized benchmark harness (Linux x64 & Windows x64)
cargo run --release -p dovetail-db --example bench_harness -- --suite all --rounds 3

# Start interactive CLI or PostgreSQL Wire server
cargo run --release -p dovetail-cli -- mydata.dtdb
cargo run --release -p dovetail-pgwire -- mydata.dtdb --port 5432
```
