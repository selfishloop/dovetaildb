# DovetailDB — 8-Hour Parallel Overnight Soak Report (§10 P2)

- **8-Hour Overnight Soak Status:** **`NOT RUN` (Prepared & Ready — Awaiting Explicit User Approval)**
- **24-Hour & 48-Hour Endurance Profiles:** **`NOT RUN` (Prepared — Explicitly Held Pending Separate User Approval)**
- **Reason Held:** Per user directive (*"uzun testleri hemen başlatma 8 5 saatlik falana önce ufak testler büyük testlerde benim onayımı bekle"*), the 8-hour parallel cloud soak was intentionally NOT started until all Phase A short P0/P1 hardening checks and engine bug fixes (`acabf47`, `85d2663`, `10c5937`) were verified clean.

---

## 1. Ready Execution Plan (Single Uninterrupted 8-Hour Lifecycle per Platform)

When approved, BOTH cloud VMs will run in parallel at **4 vCPU / 16 GiB** (`dovetail-bench-linux` on GCP `n2-standard-4`, `dovetail-bench-windows` on Azure `Standard_D4s_v5`) using detached execution (`systemd` on Linux, `Scheduled Task` on Windows) with automatic cloud-storage sync and automatic shutdown protection:

| Phase | Duration | Dataset | Concurrency | Workload Mix | Validation |
|---|---:|---|---|---|---|
| **Phase 1 — Fixed** | 2 hours | 100K rows (fixed size) | 32 clients (+ periodic 64/128 bursts) | 70% PK SELECT, 30% UPDATE, WAL+FULL | Per-key exact values, SUM, RSS/PSS slope |
| **Phase 2 — Growing** | 4 hours | 1M seed rows (growing) | 32 clients (+ periodic 64/128 bursts) | 70% SELECT, 20% INSERT/UPDATE/DELETE/UPSERT, 10% Range/JOIN/GROUP BY/GIN/FTS/BLOB, conn churn | Disk & WAL growth rate, VersionStore GC, exact row count |
| **Phase 3 — Mixed Stress** | 2 hours | Live DB (no server restart!) | 32 clients (+ 64/128 bursts) | Hot-row contention, long snapshots, query cancellation (`57014`), rollbacks, periodic checkpoints, conn churn | Zero deadlocks, zero panics, zero snapshot leaks |
| **Final Audit** | ~2 min | Post-soak DB | Controlled shutdown → Reopen | Exact row count, SUM + per-key check, deterministic checksum, secondary/GIN/FTS audit, deep `PRAGMA integrity_check`, post-checkpoint RSS | All acceptance criteria = 0 violations |

- **Telemetry Cadence:** Every 10 seconds to CSV/JSONL (successful ops, read/write TPS, p50/p95/p99/p99.9, conflicts/retries/timeouts, RSS/PSS/Private Bytes, CPU, WAL size, DB size, buffer pool utilization, VersionStore size, active txns, status map size, threads, FDs/handles, disk I/O, checkpoint duration, free disk space) + 5-minute progress snapshots uploaded to GCS / Azure Blob.
- **Estimated Cloud Cost (8 Hours Parallel on Both 4-vCPU VMs):** ~\$2.90 USD total (GCP ~\$1.35 + Azure ~\$1.55), keeping cumulative spend around ~\$7.50 / \$30.00 cap.
- **Honest Memory Leak Terminology:** Passing soak runs will be reported strictly as **"bellek sızıntısı gözlenmedi" (no memory leak observed over the 8-hour window)**, distinguishing cache warm-up, dataset growth, and allocator retention rather than claiming mathematical proof of zero leaks.

---

## 2. Prior Shorter Soak Evidence (Reference Only — Not a Substitute for 8h)

Prior 2-hour Fixed/Growing soak runs on commit `a3854d2` / `4972a63` are documented in [SOAK_TEST_REPORT.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/SOAK_TEST_REPORT.md) and [P2_REVALIDATION_FINAL.md](file:///D:/Vibeprojects/dovetaildb/docs/validation/P2_REVALIDATION_FINAL.md). Notably, the earlier `a3854d2` 2-hour soak was what originally exposed the autocommit lost-update bug (fixed in `6fb7991`) and Linux glibc arena retention (fixed in `4972a63`). Those earlier runs are retained solely as diagnostic baselines and are NOT counted as 8-hour soak PASS.
