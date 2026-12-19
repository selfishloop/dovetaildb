# DovetailDB vs SQLite 3.49.1 — Complete Benchmark Report

This report documents the reproducible, head-to-head release benchmarks comparing **DovetailDB** against native C **SQLite v3.49.1 (WAL mode, FTS5 & JSONB enabled)**.

## Test Methodology

- **Build Profile:** Optimized `--release` builds for all DovetailDB binaries; native C `sqlite3.dll` (`v3.49.1`) dynamically loaded via FFI.
- **Memory Budget:** Identical **64 MiB** buffer pool / page cache (`PRAGMA cache_size = -65536`) for both engines.
- **Durability Parity:** Both engines run in WAL mode with identical durability settings per test (`NORMAL` for bulk load, `FULL` with real OS `fsync` for durable concurrent commits). DovetailDB runs with all power-loss hardening active (A/B Meta Page, `.dtdwb` Doublewrite Buffer, NO-STEAL guard, hardware CRC32C).
- **Exact Result Verification:** Every benchmark asserts identical row counts, aggregate sums, or checksums between DovetailDB and SQLite before reporting timings.

---

## Executive Speedup Overview

![DovetailDB vs SQLite 3.49.1 Speedup Overview](assets/bench_speedup_overview.png)

---

## 1. Core OLTP & Group Commit WAL (`bench_vs_sqlite`)

**Dataset:** `100,000` rows | **Cache:** `64 MiB`

| Benchmark | DovetailDB | SQLite 3.49.1 (WAL) | Speedup |
| :--- | ---: | ---: | ---: |
| 1. Bulk Insert 100K rows (`WAL + NORMAL`) | **37.38 ms** | 115.03 ms | **3.08× faster** |
| 2. 50K Random Point Lookups (`PK FastPath`) | **24.16 ms** | 169.35 ms | **7.01× faster** |
| 3. 100K Full Scan + Filter + `SUM` | **2.55 ms** | 4.52 ms | **1.78× faster** |
| 4. 8-Thread 800 Durable Commits (`WAL + FULL`) | **112.75 ms** | 620.01 ms | **5.50× faster** |

- **Equivalence Verified:** `scan count = 49,999`, `sum = 25,024,999`, `lookup checksum = 2,487,718,740`.
- **WAL Efficiency:** 100K rows WAL = `16.31 MiB`. Under 8-thread contention, Leader-Follower Group Commit merged **800 durable commits into 211 `fsync` calls**.

---

## 2. ACID Transactions, Savepoints & MVCC (`bench_txn_vs_sqlite`)

**Cache:** `64 MiB` | **Result:** **6 / 6 wins** over SQLite 3.49.1 (WAL)

![OLTP & ACID Transaction Latency Comparison](assets/bench_oltp_txn.png)

| Transaction Workload | DovetailDB | SQLite 3.49.1 (WAL) | Speedup |
| :--- | ---: | ---: | ---: |
| T1: 1-Thread Durable Transfer (`200× FULL`) | **112.37 ms** *(1,780 tx/s)* | 128.80 ms *(1,553 tx/s)* | **1.15× faster** |
| T2: 8-Thread Durable Transfer (`400× FULL`) | **64.80 ms** *(6,172 tx/s)* | 375.41 ms *(1,065 tx/s)* | **5.79× faster** |
| T3: Bulk Explicit Txn (`10K INSERTs, NORMAL`) | **6.10 ms** *(1.64M op/s)* | 7.05 ms *(1.42M op/s)* | **1.16× faster** |
| T4: `SAVEPOINT` + `ROLLBACK TO` (`1K` cycles) | **4.35 ms** *(229,853 sp/s)* | 6.06 ms *(165,011 sp/s)* | **1.39× faster** |
| T5: Full `ROLLBACK` (`20 × 500` rows undone) | **3.02 ms** *(3.31M op/s)* | 7.79 ms *(1.28M op/s)* | **2.58× faster** |
| T6: Mixed MVCC (`4 Readers + 4 FULL Writers`) | **63.67 ms** *(5,026 tx/s)* | 197.28 ms *(1,622 tx/s)* | **3.10× faster** |

---

## 3. Native Binary JSON (`DJB`) & GIN Indexes (`bench_mvcc_json_vs_sqlite`)

**Dataset:** `50,000` nested JSON documents | **Cache:** `64 MiB`

| JSON Benchmark (50K Nested Docs) | DovetailDB (`DJB`) | SQLite 3.49.1 | Speedup |
| :--- | ---: | ---: | ---: |
| 1. Parse + Load 50K Binary JSON (`DJB` vs `JSONB`) | **89.47 ms** | 89.89 ms | **1.00× (parity)** |
| 2a. Unindexed Nested Path Scan (vs SQLite `TEXT`) | **2.33 ms** | 29.23 ms | **12.54× faster** |
| 2b. Unindexed Nested Path Scan (vs SQLite `JSONB`) | **2.33 ms** | 10.53 ms | **4.52× faster** |
| 3. Indexed Path Expression Lookup (`city = 'Trabzon'`) | **0.04 ms** | 0.32 ms | **7.64× faster** |
| 4a. Deep `@>` Containment Scan (Unindexed) | **4.19 ms** | 11.29 ms | **2.69× faster** |
| 4b. Deep `@>` Containment (**Dovetail GIN** vs SQLite) | **0.47 ms** | 11.29 ms | **24.16× faster** |

- **Storage Footprint (50K nested docs):**
  - Raw JSON: `8.19 MiB`
  - SQLite `JSONB`: `6.71 MiB`
  - **DovetailDB `DJB`**: **`5.59 MiB`** (**31.8% smaller than Raw JSON**, **16.8% smaller than SQLite JSONB**)
- **Equivalence Verified:** `city = 'Trabzon'` → `5,000` rows; `@> (Istanbul + vip)` → `1,000` rows.

---

## 4. Multi-Table SQL JOINs & Bloom Filter Pushdown (`bench_sql_joins_vs_sqlite`)

**Dataset:** `10,000` users × `1,000` products × `50,000` orders (with JSONB) | **Cache:** `64 MiB`

| Prepared SQL Benchmark | DovetailDB SQL | SQLite 3.49.1 (WAL) | Speedup |
| :--- | ---: | ---: | ---: |
| 1. 3-Table `INNER JOIN` + `GROUP BY` + `ORDER BY` | **4.24 ms** | 20.10 ms | **4.74× faster** |
| 2. Selective 2-Table JOIN (Bloom Filter Pushdown) | **1.76 ms** | 11.41 ms | **6.49× faster** |
| 3. Hybrid Relational + JSONB `@>` GIN JOIN | **2.88 ms** | 7.77 ms | **2.70× faster** |
| 4. 10K Prepared SQL PK Point Lookups (`WHERE id = $1`) | **20.30 ms** | 38.00 ms | **1.87× faster** |

- **Equivalence Verified:** 3-Join revenue = `65,600,000`; Bloom revenue = `5,700,000`; JSON-GIN revenue = `562,500`.

---

## 5. Full-Text Search (Okapi BM25) vs SQLite FTS5 (`bench_fts_vs_sqlite`)

**Dataset:** `50,000` documents | **Cache:** `64 MiB` | **Result:** **6 / 6 wins** over SQLite FTS5

![JSONB, SQL JOINs and FTS5 Latency Comparison](assets/bench_json_sql_fts.png)

| FTS Benchmark (50K Docs) | DovetailDB FTS | SQLite FTS5 | Speedup |
| :--- | ---: | ---: | ---: |
| 1. Build Full-Text Inverted Index (50K docs) | **166.99 ms** | 203.19 ms | **1.22× faster** |
| 2. Multi-Term `AND` Search (`'rust wal'`) | **0.11 ms** | 0.22 ms | **1.94× faster** |
| 3. Prefix + Term (`'dovetail* istanbul'`) | **0.04 ms** | 0.17 ms | **4.18× faster** |
| 4a. Top-20 BM25 Ranked (Direct Corpus Index) | **0.05 ms** | 1.54 ms | **30.67× faster** |
| 4b. Top-20 BM25 Ranked (Prepared SQL) | **0.06 ms** | 1.54 ms | **27.62× faster** |
| 5. Exact Phrase Search (`'"group commit"'`) | **0.02 ms** | 0.12 ms | **6.66× faster** |

- **Equivalence Verified:** `'rust wal'` = `1,500`; `'dovetail* istanbul'` = `500`; Top-20 = `20`; `'"group commit"'` = `500`.

---

## 6. Isolated-Process RAM & On-Disk Footprint (`bench_footprint_vs_sqlite`)

Each engine runs in its own fresh OS child process (`64 MiB` cache limit) measured via Win32 `K32GetProcessMemoryInfo` (`PeakWorkingSetSize` and live `WorkingSetSize`) alongside post-checkpoint and `VACUUM INTO` file sizes.

![Isolated-Process RAM and On-Disk Footprint](assets/bench_footprint.png)

| Scenario | DT `.dtdb` | SQ `.db` | DT Peak RSS | SQ Peak RSS | DT Live RSS | SQ Live RSS |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| S1: Tiny DB (100 rows, 64 MiB cap) | `48.0 KiB` | `8.0 KiB` | **4.89 MiB** | 5.30 MiB | **4.78 MiB** | 5.22 MiB |
| S2: OLTP 100K Rows + Scalar Index | `16.03 MiB` | `7.04 MiB` | `31.20 MiB` | `22.52 MiB` | `21.95 MiB` | `14.42 MiB` |
| S3a: 50K JSONB (Apples-to-Apples, No GIN) | `9.17 MiB` | `6.99 MiB` | `23.89 MiB` | `22.21 MiB` | `15.45 MiB` | `14.58 MiB` |
| S3b: 50K JSONB (+GIN vs SQLite No-GIN) | `14.95 MiB` | `6.99 MiB` | `52.02 MiB` | `22.20 MiB` | `22.06 MiB` | `14.59 MiB` |
| S4: 50K Docs Full-Text (FTS vs FTS5) | `10.83 MiB` | `10.52 MiB` | `34.21 MiB` | `30.57 MiB` | **18.14 MiB** | 18.88 MiB |
| S5: 5K Medium Docs (~2 KiB ea, ~10 MiB raw) | **848.0 KiB** *(11.8× smaller)* | `9.80 MiB` | **16.97 MiB** | 28.64 MiB | **7.44 MiB** | 17.95 MiB |
| S6: 1K Large Docs (~16 KiB ea, ~16 MiB raw) | **336.0 KiB** *(47.7× smaller)* | `15.64 MiB` | **15.44 MiB** | 42.05 MiB | **6.25 MiB** | 24.73 MiB |

- **Why S2 is ~8–9 MiB larger than SQLite:** Every DovetailDB row stores a 16-byte MVCC `(xmin, xmax)` header (enabling lock-free multi-writer Snapshot Isolation), fixed 8-byte columns for O(1) offset reads, and 16-byte Umbra-style German String headers — trading ~70 B/row for **3×–7×** OLTP query speed.
- **Why S5 & S6 are 11.8×–47.7× smaller (and use 2.4×–4.0× less RAM):** DovetailDB's inline LZ block compressor automatically compresses rows `>= 1 KiB` (saving >= 20%) directly inside B+Tree leaves, avoiding 16 KiB overflow pages and shrinking both disk and BufferPool RAM.

---

## Reproducing Locally

```powershell
cargo run --release -p dovetail-db --example bench_vs_sqlite
cargo run --release -p dovetail-db --example bench_txn_vs_sqlite
cargo run --release -p dovetail-db --example bench_mvcc_json_vs_sqlite
cargo run --release -p dovetail-db --example bench_sql_joins_vs_sqlite
cargo run --release -p dovetail-db --example bench_fts_vs_sqlite
cargo run --release -p dovetail-db --example bench_footprint_vs_sqlite
```
