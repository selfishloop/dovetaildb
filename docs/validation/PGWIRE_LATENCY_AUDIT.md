# P0-1 — `#38` PG Wire Pipeline Latency Measurement Audit (`PGWIRE_LATENCY_AUDIT.md`)

## Metadata
- **Git Commit:** `cee891c` (+ audit fix in `crates/dovetail-pgwire/examples/pgwire_bench/suite_proto.rs`)
- **Build Profile:** `--release` (`opt-level = 3`)
- **Hardware:** AMD Ryzen 7 7840HS (8C/16T), 15.3 GiB RAM (Windows host) / 7.4 GiB VM RAM (Linux WSL2 container)
- **Operating Systems:** Windows `10.0.26300.0` (`rustc 1.99.0`) and Linux `6.18.33.2-microsoft-standard-WSL2` (`rustc 1.100.1`)
- **PostgreSQL Reference Version:** N/A (wire pipelining protocol semantics verified against PG v3.0 `Parse`/`Bind`/`Execute`/`Sync` specification)
- **Workload Parameters:** Prepared `SELECT v FROM kv WHERE id = $1`, `>= 100,000` queries per depth (`d=1, 8, 32, 128, 512`), separate warm-up, separate uninstrumented & instrumented measurement passes, monotonic `std::time::Instant` high-resolution clock
- **Raw Data:** [win_29_46_final.json](./raw/windows/win_29_46_final.json), [linux_29_46_52.json](./raw/linux/linux_29_46_52.json)

---

## 1. Audit Finding & Root Cause (Before vs After)

### What Was Wrong (Baseline)
In baseline `suite_proto.rs:856`, `#38` pushed `batch_elapsed_us / depth as f64` into the per-query latency histogram and reported that amortized figure as `p50 = 2.6 µs` / `p99 = 3.2 µs` at `d = 512`.

- **Why that was invalid:** `batch_elapsed / depth` is **amortized throughput cost per query (`1 / QPS`)**, NOT individual end-to-end query latency! In a depth-512 pipeline, query #1 waits for network flush + server execution, while query #512 waits behind 511 prior queries in the same batch before its `CommandComplete` arrives.

### Minimal Correct Fix
`run_38_query_pipelining` was rewritten to measure **7 independent metrics** per depth (`d ∈ {1, 8, 32, 128, 512}`), each with `>= 100,000` queries:
1. **Uninstrumented Throughput (QPS):** zero per-query clock calls inside the hot loop.
2. **Instrumented Throughput (QPS) & Overhead %:** recording monotonic `Instant::now()` at exact send enqueue and exact response completion per query.
3. **Amortized Cost per Query (`µs`):** `1e6 / uninstrumented_qps`.
4. **Individual End-to-End Query Latency (`p50 / p95 / p99 / p99.9 / max`):** `recv_done[i] - send_time[i]` for every query `i`.
5. **Batch Completion Latency (`p50 / p99 / max`):** `sync_ready_time - batch_start_time`.
6. **Time to First Response (TTFR `p50 / p99`):** `first_response_done - batch_start_time`.
7. **Time to Final Response (TTLR `p50 / p99`):** `last_response_done - batch_start_time` (plus `outstanding_depth = d`).

---

## 2. Windows x64 Results (`100,000+` queries / depth)

| Depth (`d`) | Queries | Uninst QPS | Inst QPS | Inst Overhead | Amort (µs) | Indiv p50 (µs) | Indiv p95 (µs) | Indiv p99 (µs) | Indiv p99.9 (µs) | Indiv max (µs) | Batch p50 / p99 (µs) | TTFR p50 / p99 (µs) | TTLR p50 / p99 (µs) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---|---|
| **1** | 100,000 | 24,536 | 24,963 | -1.7% | 40.76 | 34.6 | 70.3 | 106.4 | 147.8 | 1,017.9 | 34.8 / 106.8 | 34.6 / 106.4 | 34.6 / 106.4 |
| **8** | 100,000 | 130,211 | 124,983 | +4.0% | 7.68 | 54.8 | 105.2 | 132.0 | 183.6 | 975.6 | 56.0 / 133.5 | 54.6 / 131.8 | 55.9 / 133.3 |
| **32** | 100,000 | 240,105 | 240,264 | -0.1% | 4.16 | 116.4 | 186.8 | 220.1 | 376.1 | 822.1 | 121.4 / 224.3 | 115.6 / 219.1 | 121.3 / 224.1 |
| **128** | 100,096 | 320,164 | 309,731 | +3.3% | 3.12 | 366.9 | 504.3 | 552.6 | 927.3 | 931.7 | 386.6 / 570.3 | 364.0 / 549.9 | 386.5 / 570.1 |
| **512** | 100,352 | **359,311** | **349,126** | +2.8% | **2.78** | **1,044.6** | **1,473.3** | **1,641.3** | **2,030.3** | **2,035.6** | 1,425.1 / 1,787.1 | 614.3 / 852.7 | 1,424.8 / 1,786.9 |

---

## 3. Linux x64 Results (`100,000+` queries / depth, WSL2 Container)

| Depth (`d`) | Queries | Uninst QPS | Inst QPS | Inst Overhead | Amort (µs) | Indiv p50 (µs) | Indiv p95 (µs) | Indiv p99 (µs) | Indiv p99.9 (µs) | Indiv max (µs) | Batch p50 / p99 (µs) | TTFR p50 / p99 (µs) | TTLR p50 / p99 (µs) |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---|---|
| **1** | 100,000 | 10,708 | 10,730 | -0.2% | 93.39 | 86.5 | 121.8 | 146.1 | 189.2 | 4,304.6 | 86.7 / 146.4 | 86.5 / 146.1 | 86.5 / 146.1 |
| **8** | 100,000 | 74,455 | 74,554 | -0.1% | 13.43 | 99.1 | 139.9 | 164.4 | 198.7 | 831.0 | 100.0 / 165.6 | 98.9 / 164.2 | 99.8 / 165.4 |
| **32** | 100,000 | 202,865 | 198,582 | +2.1% | 4.93 | 151.1 | 197.3 | 229.0 | 294.8 | 348.6 | 154.3 / 233.2 | 150.3 / 228.9 | 154.2 / 233.0 |
| **128** | 100,096 | 367,934 | 355,044 | +3.5% | 2.72 | 328.0 | 427.3 | 464.3 | 1,070.7 | 1,070.8 | 340.2 / 470.7 | 324.1 / 457.9 | 340.1 / 470.5 |
| **512** | 100,352 | **454,565** | **447,768** | +1.5% | **2.20** | **826.3** | **1,171.9** | **1,307.7** | **1,607.7** | **1,611.8** | 1,097.3 / 1,445.0 | 476.4 / 657.8 | 1,097.2 / 1,444.9 |

---

## 4. Before / After & Correctness Verification

| Metric (`d=512`, Windows) | Baseline (Buggy) | After Audit Fix | Delta / Interpretation |
|---|---:|---:|---|
| Throughput (Uninstrumented) | 360,142 QPS | 359,311 QPS | -0.2% (identical server speed) |
| Reported "p50" | `2.6 µs` *(wrong: amortized)* | **Amortized:** `2.78 µs` / **Real Indiv E2E p50:** `1,044.6 µs` | Real E2E latency is **375× higher** than amortized cost because of head-of-line batch queueing |
| Reported "p99" | `3.2 µs` *(wrong: amortized)* | **Real Indiv E2E p99:** `1,641.3 µs` / **p99.9:** `2,030.3 µs` | Accurately reflects tail queueing inside 512-query batch |
| Instrumentation Overhead (`d=512`) | Unmeasured | `+2.8%` (Windows) / `+1.5%` (Linux) | Quantified & separated from uninstrumented QPS |

### Protocol Invariants Preserved (Both Windows & Linux)
- **Response Ordering (`orderErr`):** `0` out-of-order responses across `500,448` pipelined queries per platform.
- **Error Recovery Inside Pipeline (`midErrRec`):** **PASS** for `Parse` (`42P01`), `Bind` (`08P01`), and `Execute` (`23505`) errors followed by `Sync` boundary resynchronization.
- **Post-Error Recovery (`postOK`):** **PASS** (`SELECT 1` succeeds cleanly after Sync).

## Known Limitations
- Because the benchmark runs on loopback (`127.0.0.1`), TTFR at `d=512` (`614 µs` Win / `476 µs` Linux) reflects server-side `BufWriter` flush timing (flushing at `Sync` or when the 8 KiB buffer fills), not WAN RTT.
