# Cloud Infrastructure & Cost Report (§3)

- **Budget Cap:** `$30.00 USD`
- **Credit Balance Verification:** Remaining trial credit balances on GCP and Azure cannot be queried via `gcloud` / `az` CLI; costs below are calculated transparently from published on-demand list prices and exact VM wall-clock runtimes.
- **VM Cleanup Policy:** Both VMs were restored to 4 vCPU and **STOPPED / DEALLOCATED (NOT deleted)** so disk state stays ready for the scheduled 8-hour parallel Overnight Soak. Untouched project VM `siftwake-bench-linux` was never modified.

## Actual Wall-Clock Compute & Estimated Spend (Blok 1 — Phases 1–3)

| Resource | Provider / Region | Machine / Spec | Active Duration | Unit Rate (USD/hr) | Est. Cost (USD) | Final State |
|---|---|---|---:|---:|---:|---|
| `dovetail-bench-linux` (Phase 2) | GCP `europe-west4-a` | `n2-standard-4` (4 vCPU / 16 GB) | ~2.30 hr | ~$0.214 | ~$0.49 | Resized to 8v -> back to 4v |
| `dovetail-bench-linux` (Phase 3) | GCP `europe-west4-a` | `n2-standard-8` (8 vCPU / 32 GB) | ~1.40 hr | ~$0.428 | ~$0.60 | **TERMINATED (`n2-standard-4`)** |
| `dovetail-bench-windows` (Phase 2) | Azure `swedencentral` | `Standard_D4s_v5` (4 vCPU / 16 GB + Win Server 2022) | ~3.45 hr | ~$0.376 | ~$1.30 | **VM deallocated (`Standard_D4s_v5`)** |
| Persistent SSD Disks + Storage + Egress | GCP + Azure | 150 GB pd-ssd + 128 GB Premium SSD + Blob/GCS | 1 day | — | ~$0.80 | Preserved for 8h soak |
| **Total Blok 1 (Phases 1–3)** | — | — | — | — | **~$3.19 USD** | **Well within $30.00 budget (~10.6%)** |

- **Projected Tomorrow's 8-Hour Parallel Overnight Soak (4 vCPU Linux + 4 vCPU Windows):** ~`8.5 hr × ($0.214 + $0.376)` ≈ **`~$5.02 USD`** -> Projected cumulative total ≈ **`~$8.21 USD`** (< 28% of `$30.00` cap).

## Validation and comparison for `v0.2.0-beta.2` (2026-12-22)

| Resource | Machine | Running | Unit rate (USD/hr) | Est. cost (USD) | Final state |
|---|---|---:|---:|---:|---|
| `dovetail-bench-linux` | GCP `n2-standard-4` | ~1.6 hr | ~$0.214 | ~$0.34 | **TERMINATED** |
| `dovetail-bench-windows` | Azure `Standard_D4s_v5` | ~2.1 hr | ~$0.376 | ~$0.79 | **Deallocated** |

About $1.13 for computing, calculated from the list prices above. Disks and storage are not included. No machine was created or deleted.
