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

**Dataset:** `50,000` documents | **Cache:** `64 MiB`

![JSONB, SQL JOINs and FTS5 Latency Comparison](assets/bench_json_sql_fts.png)

| FTS Benchmark (50K Docs) | DovetailDB FTS | SQLite FTS5 | Speedup |
| :--- | ---: | ---: | ---: |
| 1. Build Full-Text Inverted Index (50K docs) | 230.93 ms | **218.76 ms** | 0.95× *(parity)* |
| 2. Multi-Term `AND` Search (`'rust wal'`) | **0.05 ms** | 0.23 ms | **4.33× faster** |
| 3. Prefix + Term (`'dovetail* istanbul'`) | **0.02 ms** | 0.16 ms | **6.80× faster** |
| 4a. Top-20 BM25 Ranked (Direct Corpus Index) | **0.08 ms** | 1.42 ms | **18.38× faster** |
| 4b. Top-20 BM25 Ranked (Prepared SQL) | **0.04 ms** | 1.42 ms | **32.26× faster** |
| 5. Exact Phrase Search (`'"group commit"'`) | 0.12 ms | **0.09 ms** | 0.79× *(both ~0.1 ms)* |

- **Equivalence Verified:** `'rust wal'` = `1,500`; `'dovetail* istanbul'` = `500`; Top-20 = `20`; `'"group commit"'` = `500`.

---

## Reproducing Locally

```powershell
cargo run --release -p dovetail-db --example bench_vs_sqlite
cargo run --release -p dovetail-db --example bench_txn_vs_sqlite
cargo run --release -p dovetail-db --example bench_mvcc_json_vs_sqlite
cargo run --release -p dovetail-db --example bench_sql_joins_vs_sqlite
cargo run --release -p dovetail-db --example bench_fts_vs_sqlite
```
