# DovetailDB — Production Hardening & Reliability Validation Report (Phase A Complete)

- **Engine Version:** `v0.2.0-beta.1` (Zero external production dependencies)
- **Final Hardened Commit:** `10c5937` (`main`, 9 clean local commits from `f14778b` → `10c5937`; zero push/tag/release)
- **Date (UTC):** `2026-12-22`
- **Compiler & Profile:** `rustc 1.99.0 (b940084d7 2026-09-28)`, `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`)
- **Cloud Environments (Both Verified STOPPED / DEALLOCATED Upon Completion):**
  - **Linux x64:** GCP `dovetail-bench-linux` (`n2-standard-4`, 4 vCPU / 16 GiB RAM, 150 GB `pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7, SQLite 3.49.1)
  - **Windows x64:** Azure `dovetail-bench-windows` (`Standard_D4s_v5`, 4 vCPU / 16 GiB RAM, Premium SSD, Windows Server 2022, PostgreSQL 18, SQLite 3.49.1)
- **Artifact Integrity (SHA-256 Verified):**
  - `hardening_53cefed`: Linux **33/33 OK**, Windows **38/38 OK**
  - `hardening_10c5937`: Linux **6/6 OK**, Windows **34/34 OK**
- **Cloud Spend:** Phase A hardening + targeted `10c5937` revalidation added ~\$0.75 USD → cumulative project cloud spend **~\$4.30 USD / \$30.00 budget cap**.

> **UPDATE 2026-12-22 — NOT production-ready at `10c5937`.** **FIXED in `dfbee13` (local commit, 2026-12-22):** 0/60 bad repro iterations, 103/103 workspace tests, 9/9 failpoint and 9/9 durability scenarios on local Windows. Linux cloud: PASS (`KNOWN_LIMITATIONS.md`, History). **P0 — lost updates under buffer-pool eviction (affects `10c5937` and earlier).** When the working set exceeds the buffer pool and 2+ writers run concurrently, a page can be evicted and its frame reused between the evictor's `pin_count == 0` check and the page-table unmap. A late pinner then works on the wrong page. Acknowledged autocommit `UPDATE`s are silently lost (`integrity_check` still reports `ok`); one repro run also returned `Corruption("Unexpected EOF reading page ...")`. Present since `c4d0dec` (v0.1.0). Local Windows repro: `10c5937` lost updates in 44/60 iterations (86 updates), a scratch copy with the proposed fix in 0/60. Not seen with 1 writer or with data that fits the pool. Evidence: [eviction_race/](cloud/hardening_10c5937/eviction_race/) (`repro.rs`, `results.txt`, `proposed_fix.patch`).
>
> **State at `f245187`:** **one P0 bug was found later (2026-12-23): duplicates in `UNIQUE` columns under concurrent writes and rollbacks. It affects `v0.2.0-beta.2` and is fixed in `c1774cb` (local commit; Linux cloud: PASS, Windows cloud: `NOT RUN`).** The remaining limits are in `KNOWN_LIMITATIONS.md`. The short validation on Linux (GCP) passed: 137/137 tests, durability 9/9, crash failpoints 9/9. The Windows cloud run (Azure) passed too: 137/137, 9/9, 9/9. The 8 h soak is `NOT RUN`. `integrity_check` did not compare index contents before `f245187`, so its earlier `ok` results do not cover them. Fixed locally: `ALTER TABLE` breaking indexes, constraints and open transactions (`30a02ca`), renames lost after reopening (`21d4db6`), numbers in JSON path indexes (`ff9fb0b`), crash after DDL with an open transaction (`daaa21b`), `VACUUM` losing concurrent writes (`e5e306b`), `CREATE INDEX` missing rows being changed (`addb4cd`), concurrent writers losing GIN/full-text entries (`9924d5e`), index lookups missing older row versions (`72a4893`; the slowdown with many old versions is fixed in `e68fac2`), wrong scan results during rollbacks (`72eeefc`), rows missing from reads outside a transaction (`ac63aea`). Workspace tests 128/128, failpoints 9/9, durability 9/9 on local Windows. Details: `KNOWN_LIMITATIONS.md`, History.
>
> **Two more P0 bugs were found the same day:** checkpoint stale/skipped pages (fixed in `3ae77a6`) and WAL recovery misplacing rows (fixed in `99c723d`). The §2 `mid_group_commit_kill` PASS is not conclusive. Details: `KNOWN_LIMITATIONS.md`, History.
>
> The §3 "0 engine bugs" and §5 "0 regression" rows below predate this recheck; see also `PERFORMANCE_REGRESSIONS.md`.

---

## 1. Executive Scorecard — Phase A (P0 + P1) & Phase B (Held for Approval)

| Section | Validation Scope | Linux x64 | Windows x64 | Overall Status |
|---|---|---:|---:|---|
| **§2 P0** | Transaction Semantics & WAL+FULL Durability (9 scenarios + process kill) | **9/9 PASS** | **9/9 PASS** | **PASS** |
| **§3 P0** | Concurrent Correctness (Native + PG Wire, 1..64w, Races, Write-Skew) | **15/15 PASS** | **10/15 PASS, 5 PARTIAL\*** | **PASS (0 engine bugs)** |
| **§4A P0** | Deterministic Crash Failpoints (9/9 hooks, `--features failpoints`) | **9/9 PASS** | **9/9 PASS** | **PASS** |
| **§4B P0** | Isolated `ENOSPC` Disk-Full Injection & Recovery (`8 MiB tmpfs`) | **PASS** | `NOT RUN` (no isolated vol) | **PASS (Linux)** |
| **§4C P0** | Real GCP VM Hard Reset (3 consecutive rounds, external ACK log) | **3/3 PASS (1,407/1,407)** | `NOT APPLICABLE` | **PASS** |
| **§5 P1** | 5-Round Alternating A/B Regression Audit (`1558138` vs `53cefed`) | **PASS (+1.2%..+5.5%)** | Revalidated via §7 | **PASS (0 regression)** |
| **§6 P1** | Real Dirty Checkpoint Validation (100K / 1M / 10M, 16M & 64M pool) | **16/16 PASS** | **16/16 PASS** | **PASS** |
| **§7 P1** | Workspace Release Tests + Linux UDS + SQLite `3.49.1` Parity | **PASS (100%)** | **PASS (100%)** | **PASS** |
| **§7 P1** | C-ABI Contract & Timestamp Precision (`c_abi_validation.c`) | **22/22 PASS** | **22/22 PASS** | **PASS** |
| **§7 P1** | Real Driver Matrix vs PostgreSQL 18 (9 Drivers, 23 checks each) | **9/9 (205/205)** | **9/9 (205/205)** | **PASS (100% Parity)** |
| **§7 P1** | Windows PG Wire `#30 Storm`, `#39 256c Readers`, `#32 20K Churn` | **PASS (prior 23/23)** | **3/3 PASS (`err=0`)** | **PASS** |
| **§8 P1** | Fair Memory Audit vs PG 18 (`100 idle`, `100 active`, `256 active`) | **20.1×–23.0× less PSS** | **46.1×–48.5× less Priv** | **PASS** |
| **§9 P2** | Expanded 4v/8v CPU & Allocator Scaling on `10c5937` | `NOT RUN` *(approval)* | `NOT RUN` *(4v quota)* | **NOT RUN (Held)** |
| **§10 P2** | 8-Hour Parallel Overnight Soak (24h/48h also held) | `NOT RUN` *(approval)* | `NOT RUN` *(approval)* | **NOT RUN (Held)** |

\* Windows `same_pk` 16w/32w/64w had `0` lost updates, `0` corruption, `0` starved clients; a small share (`0.2%–2.9%`) hit the client 200-retry budget under 3.0 ms Azure SSD single-row serialization.

---

## 2. Real Engine & Harness Bugs Caught and Fixed in Phase A

Every bug discovered during hardening was reproduced locally, fixed at root cause in an isolated commit with regression tests, and re-verified on both cloud VMs:

| Commit | Category | Root Cause Found | Fix & Verification |
|---|---|---|---|
| `f14778b` | Build / Linux UDS | PG Wire test helpers required concrete `&mut TcpStream`, failing `#[cfg(unix)]` compilation on Linux | Generic `&mut impl Read/Write`; `cargo test --release --workspace` passes on Linux |
| `d797e9b` | **P0 Engine (WAL)** | Group-commit follower threads could receive false `Ok(lsn)` when the leader flush failed (`ENOSPC`/I/O error) | Propagate `failed_up_to_lsn` + `last_flush_err` to all followers; best-effort 8B zero-sentinel partial tail cleanup; 8-thread unit test |
| `910de8f` | **P0 Engine (VACUUM)** | Crash mid-`replace_with_compacted_file` could leave truncated `.dtdb` | CRC32C-verified `<db>.dtvacuum.ready` marker + atomic `recover_interrupted_vacuum()` on `Database::open()` |
| `7819da1` | **P0 Test Infra** | Need deterministic mid-operation crash testing without production overhead | 9 opt-in failpoints compiled strictly under `--features failpoints` (9/9 PASS on both OS) |
| `9749968` | **P1 C-ABI** | `dt_column_text()` returned raw epoch digits instead of ISO-8601; public timestamp unit undocumented | Documented exact contract in `include/dovetail.h` (whole-second epoch `INT64`, ISO-8601 `TEXT`); **22/22 C-ABI PASS** on both OS |
| `a1933b5` | **P1 Harness (`#32`)** | Client-initiated TCP close left 20K Windows client sockets in `TIME_WAIT` causing `WSAEADDRINUSE 10048` | `terminate_graceful()` server-close + 4 loopback IPs → Windows `#32` **20,000/20,000, `0` errors, `0` addrInUse** |
| **`acabf47`** | **P0 Engine (MVCC)** | Autocommit & batch `INSERT` re-using a recently `DELETE`d PK dropped the tombstone without pushing it to `VersionStore`, breaking open snapshot isolation (`snapshot_isolated: false`) | Push both live rows (`xmax==0`) and committed tombstones (`xmax!=0`) to `VersionStore` when snapshots are active; **100% PASS** on both OS |
| **`85d2663`** | **P0 Engine (Storage)** | Fuzzy Phase-1 checkpoint pre-flush & mid-flight dirty page eviction wrote partial B+Tree / catalog updates to `.dtdb` ahead of `MetaHeader`, causing `mid_checkpoint_kill` `ic=ERR` on Windows and zero-hole page corruption on tiny pools | Spill all evicted dirty pages to private `.dtspill`; remove fuzzy Phase-1 pre-flush & mid-DML `update_meta`; flush all dirty+spilled pages atomically at `checkpoint()`; Windows `mid_checkpoint_kill` **PASS (`ic=OK`)** |
| **`10c5937`** | **P1 Harness (`#39`)** | Recording `t_lvl = Instant::now()` after `barrier.wait()` allowed 256 worker threads to preempt the main thread for ~50s on Windows 4v, producing bogus `1.12M QPS` & `10060` read timeouts | Switched to `Mutex+Condvar` gate capturing `t_lvl` strictly before waking workers → Windows `#39` **PASS (`err=0`, realistic `103K QPS @256c`, `p99 = 78.5 µs`)** |

---

## 3. §8 Fair Memory Methodology — DovetailDB vs PostgreSQL 18 (All Processes)

Shared memory is **never** double-counted: Linux uses **PSS** (Proportional Set Size) + **Private Total** across all `postgres` processes; Windows uses **Private Bytes** + **Working Set** across all `postgres.exe` processes.

![Fair Memory Audit](file:///D:/Vibeprojects/dovetaildb/docs/validation/charts/hardening_mem_audit_pss.svg)

| Platform & Scenario | DovetailDB (1 proc) | PostgreSQL 18 (All procs) | Fair Memory Advantage |
|---|---:|---:|---:|
| **Linux — 100 Idle Conns** | **8.53 MiB PSS** (`8.43 MiB` Priv) | 182.29 MiB PSS (`157.95 MiB` Priv, 109 procs) | **21.4× less PSS** |
| **Linux — 100 Active Conns** | **9.09 MiB PSS** (`8.98 MiB` Priv) | 182.30 MiB PSS (`157.78 MiB` Priv, 109 procs) | **20.1× less PSS** |
| **Linux — 256 Active Conns** | **17.26 MiB PSS** (`17.16 MiB` Priv) | 396.77 MiB PSS (`371.44 MiB` Priv, 265 procs) | **23.0× less PSS** |
| **Windows — 100 Idle Conns** | **10.41 MiB Priv** (`10.20 MiB` WS) | 479.43 MiB Priv (`1,600 MiB` WS sum, 110 procs) | **46.1× less Private** |
| **Windows — 100 Active Conns** | **10.41 MiB Priv** (`10.27 MiB` WS) | 479.45 MiB Priv (`1,624 MiB` WS sum, 110 procs) | **46.1× less Private** |
| **Windows — 256 Active Conns** | **24.34 MiB Priv** (`19.28 MiB` WS) | 1,181.59 MiB Priv (`3,929 MiB` WS sum, 266 procs) | **48.5× less Private** |

---

## 4. Detailed Companion Reports & Charts

- **Reports:**
  - [DURABILITY_VALIDATION.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/DURABILITY_VALIDATION.md)
  - [CONCURRENCY_CORRECTNESS.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/CONCURRENCY_CORRECTNESS.md)
  - [PERFORMANCE_REGRESSIONS.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/PERFORMANCE_REGRESSIONS.md)
  - [CPU_SCALING_REPORT.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/CPU_SCALING_REPORT.md)
  - [OVERNIGHT_SOAK_8H.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/OVERNIGHT_SOAK_8H.md)
  - [KNOWN_LIMITATIONS.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/KNOWN_LIMITATIONS.md)
- **Generated SVG Charts (`docs/validation/charts/`):**
  - [hardening_ab_regression.svg](file:///D:/Vibeprojects/dovetaildb/docs/validation/charts/hardening_ab_regression.svg)
  - [hardening_cpu_per_op.svg](file:///D:/Vibeprojects/dovetaildb/docs/validation/charts/hardening_cpu_per_op.svg)
  - [hardening_mem_audit_pss.svg](file:///D:/Vibeprojects/dovetaildb/docs/validation/charts/hardening_mem_audit_pss.svg)
  - [hardening_dirty_ckpt_latency.svg](file:///D:/Vibeprojects/dovetaildb/docs/validation/charts/hardening_dirty_ckpt_latency.svg)
  - [hardening_concurrency_conflicts.svg](file:///D:/Vibeprojects/dovetaildb/docs/validation/charts/hardening_concurrency_conflicts.svg)
  - [hardening_cpu_scaling_tps.svg](file:///D:/Vibeprojects/dovetaildb/docs/validation/charts/hardening_cpu_scaling_tps.svg)
  - [hardening_tps_vs_clients.svg](file:///D:/Vibeprojects/dovetaildb/docs/validation/charts/hardening_tps_vs_clients.svg)
