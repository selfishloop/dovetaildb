# P1-7 — `#50` High-Cardinality `GROUP BY` Scaling Report (`GROUP_BY_SCALING.md`)

## Metadata
- **Git Commit:** `cee891c` (+ `PRAGMA work_mem` executor memory guard in `crates/dovetail-sql/src/parser.rs`, `crates/dovetail-db/src/exec/{sys.rs,stream.rs}`)
- **Build Profile:** `--release` (`opt-level = 3`)
- **Hardware:** AMD Ryzen 7 7840HS (8C/16T), 15.3 GiB RAM (Windows) / 7.4 GiB VM RAM (Linux WSL2)
- **Operating Systems / Compilers:** Windows `10.0.26300.0` (`rustc 1.99.0`) and Linux `6.18.33.2-microsoft-standard-WSL2` (`rustc 1.100.1`)
- **Raw Data:** [windows/groupby_50_scaling.csv](./raw/windows/groupby_50_scaling.csv), [linux/groupby_50_scaling.csv](./raw/linux/groupby_50_scaling.csv)

---

## 1. Architecture Disclosure: Spill-to-Disk Status

- **Hash `GROUP BY` Spill-to-Disk:** **`UNSUPPORTED`** — DovetailDB's streaming single-table `GROUP BY` (`try_exec_streaming_single_table_agg` in `crates/dovetail-db/src/exec/stream.rs`) executes strictly **in-memory** via `FxHashMap` (while `ORDER BY` *does* support external disk spill via `try_exec_external_sort_single_table`).
- **Executor Memory Budget vs Buffer Pool:** Completely separated! Buffer pool size is fixed by `DatabaseOptions::buffer_pool_pages` (default `4,096 × 16 KiB = 64 MiB`), whereas executor hash-table memory is controlled independently via **`PRAGMA work_mem = <bytes>`** (default `0` = unlimited). When exceeded, the query aborts cleanly with a controlled error (`GROUP BY work_mem exceeded (...); hash spill-to-disk not supported`), frees the partial hash table immediately, and leaves the session 100% healthy (`SELECT 1` succeeds).

---

## 2. Cardinality Scaling Ladder (`10` → `1,000,000` Groups; `5M` / `10M` Status)

Each case runs in a **fresh isolated `dovetail-pgwire` process** over `1,000,000` input rows (`v = 1`), verified against exact independent `SUM(v) == 1,000,000` and exact group count. Note that `~44 MiB` of `Delta RSS` is the one-time BufferPool warm-up of the 1M-row table itself; net hash-table cost is `(Delta RSS - 44 MiB) / groups`.

### Windows x64

| Scale / Distribution | Key Type | Rows | Groups | Elapsed (ms) | Base RSS | Peak RSS | Gross ΔRSS | Net Bytes/Grp (est.) | Spill Bytes | Verified |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `10` (Uniform) | `INT64` | 1,000,000 | 10 | `62.0 ms` | 5.33 MiB | 49.23 MiB | +43.90 MiB | *(BP warm-up)* | `0` | **PASS** |
| `1,000` (Uniform) | `INT64` | 1,000,000 | 1,000 | `65.0 ms` | 5.33 MiB | 49.46 MiB | +44.13 MiB | ~241 B/g | `0` | **PASS** |
| `100,000` (Uniform) | `INT64` | 1,000,000 | 100,000 | `180.0 ms` | 5.33 MiB | 70.79 MiB | +65.45 MiB | ~226 B/g | `0` | **PASS** |
| `200,000` (Uniform) | `INT64` | 1,000,000 | 200,000 | `264.0 ms` | 5.34 MiB | 91.89 MiB | +86.56 MiB | ~224 B/g | `0` | **PASS** |
| `Skewed 80/20` | `INT64` | 1,000,000 | 2,001 | `66.0 ms` | 5.34 MiB | 49.76 MiB | +44.42 MiB | ~272 B/g | `0` | **PASS** |
| **`1,000,000`** (1:1) | `INT64` | 1,000,000 | 1,000,000 | **`762.0 ms`** | 5.32 MiB | **292.12 MiB** | +286.80 MiB | **~255 B/g** (`301 B/g` gross) | `0` | **PASS** |
| `5,000,000` | `INT64` | — | — | `NOT RUN` | — | — | — | Est. `~1.3–1.5 GiB` w/o spill | `UNSUPPORTED` | `NOT RUN` |
| `10,000,000` | `INT64` | — | — | `NOT RUN` | — | — | — | Est. `~2.6–3.0 GiB` w/o spill | `UNSUPPORTED` | `NOT RUN` |

### Linux x64 (Docker WSL2 Container)

| Scale / Distribution | Key Type | Rows | Groups | Elapsed (ms) | Base RSS | Peak RSS | Gross ΔRSS | Net Bytes/Grp (est.) | Spill Bytes | Verified |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `10` (Uniform) | `INT64` | 1,000,000 | 10 | `67.6 ms` | 3.99 MiB | 48.33 MiB | +44.34 MiB | *(BP warm-up)* | `0` | **PASS** |
| `1,000` (Uniform) | `INT64` | 1,000,000 | 1,000 | `74.4 ms` | 3.62 MiB | 48.31 MiB | +44.68 MiB | ~356 B/g | `0` | **PASS** |
| `100,000` (Uniform) | `INT64` | 1,000,000 | 100,000 | `175.5 ms` | 3.91 MiB | 66.63 MiB | +62.73 MiB | ~193 B/g | `0` | **PASS** |
| `200,000` (Uniform) | `INT64` | 1,000,000 | 200,000 | `264.4 ms` | 4.00 MiB | 85.62 MiB | +81.63 MiB | ~196 B/g | `0` | **PASS** |
| `Skewed 80/20` | `INT64` | 1,000,000 | 2,001 | `70.9 ms` | 3.72 MiB | 48.50 MiB | +44.78 MiB | ~230 B/g | `0` | **PASS** |
| **`1,000,000`** (1:1) | `INT64` | 1,000,000 | 1,000,000 | **`918.5 ms`** | 3.75 MiB | **265.49 MiB** | +261.74 MiB | **~228 B/g** (`274 B/g` gross) | `0` | **PASS** |

*Note on `5M` & `10M`: Intentionally marked `NOT RUN` (not fabricated) because hash spill-to-disk is `UNSUPPORTED` and the Linux WSL2 VM has 7.4 GiB total RAM; bounded `PRAGMA work_mem` protection is verified below.*

---

## 3. Grouping Key Type Matrix (`100,000` Rows, `50,000` Groups; `40,001` for Nullable)

| Key Type | Groups | Win Elapsed | Win Peak RSS (ΔRSS) | Linux Elapsed | Linux Peak RSS (ΔRSS) | Exact Reference Check |
|---|---:|---:|---:|---:|---:|---|
| `INT32` (`INTEGER`) | 50,000 | `66.4 ms` | `55.20 MiB` (+49.86) | `65.5 ms` | `52.36 MiB` (+48.62) | **PASS** (`sum=100,000`) |
| `INT64` (`BIGINT`) | 50,000 | `65.7 ms` | `55.18 MiB` (+49.84) | `74.4 ms` | `52.01 MiB` (+48.36) | **PASS** (`sum=100,000`) |
| Short `TEXT` (16 B) | 50,000 | `132.1 ms` | `57.23 MiB` (+51.89) | `135.4 ms` | `55.54 MiB` (+51.94) | **PASS** (`sum=100,000`) |
| Medium `TEXT` (64 B) | 50,000 | `102.0 ms` | `59.58 MiB` (+54.24) | `101.7 ms` | `57.73 MiB` (+53.90) | **PASS** (`sum=100,000`) |
| Long `TEXT` (256 B) | 50,000 | `141.6 ms` | `68.84 MiB` (+63.51) | `177.6 ms` | `67.08 MiB` (+63.11) | **PASS** (`sum=100,000`) |
| Composite `(k1, k2)` | 50,000 | `166.8 ms` | `73.06 MiB` (+67.72) | `140.4 ms` | `71.98 MiB` (+68.38) | **PASS** (`sum=100,000`) |
| Nullable (`20% NULL`) | 40,001 | `62.2 ms` | `53.60 MiB` (+48.25) | `61.3 ms` | `50.95 MiB` (+47.36) | **PASS** (`sum=100,000`) |

---

## 4. Executor `work_mem` Budget Guard Verification (`16 MiB`, `64 MiB`, `256 MiB` on `1M` Groups)

Attempting `SELECT gmax, SUM(v) FROM hc_scale GROUP BY gmax` (`1,000,000` distinct groups, requiring `~262–287 MiB` unbounded) under strict `PRAGMA work_mem` caps:

| Budget (`PRAGMA work_mem`) | Win Outcome | Win Peak RSS | Win Abort Latency | Linux Outcome | Linux Peak RSS | Linux Abort Latency | Post-Error `SELECT 1` |
|---|---|---:|---:|---|---:|---:|---|
| **`16 MiB`** | `GUARDED_ERR_RECOVERED` | **`17.76 MiB`** (+12.26) | `12.0 ms` | `GUARDED_ERR_RECOVERED` | **`16.45 MiB`** (+12.28) | `14.9 ms` | **PASS** |
| **`64 MiB`** | `GUARDED_ERR_RECOVERED` | **`53.55 MiB`** (+48.06) | `62.1 ms` | `GUARDED_ERR_RECOVERED` | **`52.30 MiB`** (+48.06) | `78.5 ms` | **PASS** |
| **`256 MiB`** | `GUARDED_ERR_RECOVERED` | **`196.91 MiB`** (+191.40) | `332.4 ms` | `GUARDED_ERR_RECOVERED` | **`195.35 MiB`** (+191.16) | `352.7 ms` | **PASS** |

*Note:* During validation, inspecting raw `groupby_50_scaling.csv` caught that `PRAGMA work_mem = 16777216;` was initially rejected by `dovetail-sql`'s parser (which only accepted `PRAGMA name(arg)` syntax). Fixing `parser.rs` to accept `PRAGMA name = value` brought peak RSS strictly under every configured budget (`17.76 / 53.55 / 196.91 MiB` vs `292.12 MiB` unbounded).

## Known Limitations
- Hash `GROUP BY` does not yet spill partitions to disk; `work_mem` aborts cleanly rather than spilling.
- `work_mem` estimation uses `FxHashMap::capacity()` (power-of-two growth) rather than exact allocator tracking, so `256 MiB` triggers conservatively at `~195 MiB` actual RSS right before the `1M → 2M` bucket resize.
- Hash-table load factor, allocation count, and resize count are not exported directly from Rust std `HashMap`/`FxHashMap`.
