# DovetailDB — CPU Scaling & Allocator Policy Report (§9 P2)

- **Status:** **PARTIAL — Existing 4 vCPU & 8 vCPU Cloud Baseline Verified (`1558138`); Expanded §9 Sweep on Hardened `10c5937` Marked `NOT RUN (Awaiting User Approval)`**
- **Reason Expanded Sweep Not Yet Executed:** Per user instruction (*"uzun testleri hemen başlatma 8 5 saatlik falana önce ufak testler büyük testlerde benim onayımı bekle"*), Phase B1 (resizing GCP Linux `4 → 8 vCPU` and running the full client/workload/allocator scaling sweep) has been held until explicit user approval following Phase A completion.
- **Quota & Environment Limits (Verified):**
  - **GCP Linux 4 vCPU (`n2-standard-4`):** Available & tested.
  - **GCP Linux 8 vCPU (`n2-standard-8`):** Available & tested (within `CPUS_ALL_REGIONS = 16`, leaving 4 vCPU untouched for `siftwake-bench-linux`).
  - **GCP Linux 16 vCPU & 32 vCPU:** **`ENVIRONMENT BLOCKED / NOT RUN (trial quota)`** — GCP trial quota `CPUS_ALL_REGIONS = 16` with 4 vCPU allocated to `siftwake-bench-linux` leaves 12 vCPU max headroom.
  - **Azure Windows 4 vCPU (`Standard_D4s_v5`):** Available & tested.
  - **Azure Windows 8 / 16 / 32 vCPU:** **`ENVIRONMENT BLOCKED / NOT RUN (trial quota)`** — Azure Free Trial caps regional vCPUs at 4 (`StandardDSv5Family = 4`).

---

## 1. Existing Verified Scaling Baseline — Linux x64 (`4 vCPU` vs `8 vCPU`, `1558138`)

> **Important Scope Caveat:** These measurements were collected on GCP `n2-standard-4` (4 vCPU) and `n2-standard-8` (8 vCPU) on commit `1558138` (prior to the P0/P1/P2 engine fixes in `8fad45f`..`10c5937`). Do **not** generalize 4 vCPU / 8 vCPU results to 16+ vCPU without running dedicated tests on larger hardware.

| Engine / Mode | Workload | Peak 4 vCPU | Peak 8 vCPU | Speedup | Scaling Efficiency `Eff(8)` | Same-Client (32c) 4v → 8v |
|---|---|---:|---:|---:|---:|---|
| **DovetailDB Embedded** | Read (PK) | 2,783,436 QPS | **3,176,960 QPS** | 1.14× | 57.1% | 2.74M → 3.18M QPS |
| **DovetailDB Embedded** | Write (FULL) | 28,440 TPS | **29,177 TPS** | 1.03× | 51.3% | 21.7K → 22.5K TPS |
| **DovetailDB Embedded** | Mixed 70/30 | 91,778 QPS | **99,369 QPS** | 1.08× | 54.1% | 69.0K → 77.8K QPS |
| **DovetailDB PG Wire** | Read (PK) | 175,177 QPS | **363,682 QPS** | **2.08×** | **103.8%** | 153K → 343K QPS |
| **DovetailDB PG Wire** | Write (FULL) | 41,065 TPS | **69,200 TPS** | **1.69×** | **84.3%** | 20.6K → 22.9K TPS |
| **DovetailDB PG Wire** | Mixed 70/30 | 76,533 QPS | **143,351 QPS** | **1.87×** | **93.7%** | 60.1K → 69.5K QPS |
| **PostgreSQL 18** | Read (PK) | 112,156 QPS | 233,408 QPS | 2.08× | 104.1% | 87.9K → 204K QPS |
| **PostgreSQL 18** | Write (FULL) | 32,728 TPS | 69,449 TPS | 2.12× | 106.1% | 29.8K → 41.5K TPS |
| **PostgreSQL 18** | Mixed 70/30 | 53,928 QPS | 113,415 QPS | 2.10× | 105.2% | 53.9K → 95.0K QPS |

**Key Scaling Observations:**
1. **PG Wire Read/Mixed Scales Near-Linearly (`1.87×–2.08×` from 4 → 8 vCPU)** and leads PostgreSQL 18 at both 4 vCPU (`175K` vs `112K` read; `76.5K` vs `53.9K` mixed) and 8 vCPU (`364K` vs `233K` read; `143K` vs `113K` mixed).
2. **Write Scaling Ceiling (`Embedded 1.03×`, `PG Wire 1.69×`):** At 8 vCPU, durable writes become bounded by single-disk `pd-ssd` `fsync` latency and WAL group-commit serialization.
3. **Linux Allocator Policy (`crates/dovetail-pgwire/src/main.rs`):** Tiered programmatic `mallopt(M_ARENA_MAX, N)` is active ONLY for the standalone `dovetail-pgwire` binary on Linux + GNU libc (`1..=4 vCPU → Arena 2`, `5..=8 vCPU → Arena 4`, `>8 vCPU → system default`, never overriding user `MALLOC_ARENA_MAX` or `GLIBC_TUNABLES`, never invoked inside the embedded core). See [ALLOCATOR_SCALING_REPORT.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/ALLOCATOR_SCALING_REPORT.md).

---

## 2. Planned Phase B1 Sweep (Pending User Approval)

Upon user approval, Phase B1 will re-run the full §9 matrix on the hardened `10c5937` build:
- **GCP Linux 4 vCPU + 8 vCPU:** `1/4/8/16/32/64/128` clients across Read, Write, Mixed 70/30, Hot-Key, Range Scan, JOIN/GROUP BY (Native Embedded + PG Wire) + Allocator sweep (`default`, `Arena 2`, `Arena 4`, `Arena 8`, `auto` with 3-round confirmation on top 2).
- **Azure Windows 4 vCPU:** Same workload matrix (4 vCPU only due to trial quota).
- **Estimated Runtime & Cost:** ~45–60 min total, **~\$0.45 USD** (well inside the \$30.00 project budget).
- **Full Prior Details:** [CPU_SCALING_LINUX.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/CPU_SCALING_LINUX.md) | [CPU_SCALING_WINDOWS.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/CPU_SCALING_WINDOWS.md).
