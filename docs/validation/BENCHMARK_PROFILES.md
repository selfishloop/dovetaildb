# DovetailDB Benchmark Execution Profiles & Smart Regression Selection

## 1. Execution Profiles (`dovetail-bench`)

DovetailDB provides a unified zero-dependency CLI (`crates/dovetail-pgwire/src/bin/dovetail-bench.rs`) that orchestrates native embedded validation, C-ABI FFI checks, the 30-scenario embedded vs SQLite `bench_harness`, and the 24-scenario PG Wire `pgwire_bench` (#29–#53).

| Profile | Command | Target Runtime | Scope & Guarantee |
|---|---|---:|---|
| **SMOKE** | `dovetail-bench --profile smoke` | 30–60 s | Built-in native CRUD, prepared statements, commit/rollback, duplicate PK (`23505`), MVCC snapshot isolation, PG Wire startup, reopen + `integrity_check`, plus `concurrent_write_atomicity`, `pk_uniqueness`, `timestamp_parsing`, `dovetail-ffi`, `metadata_persistence`, and `pg_differential`. |
| **QUICK** | `dovetail-bench --profile quick` | 3–5 min | Default daily development profile: correctness gate + `bench_harness --suite core` + `pgwire_bench --profile quick` (all scenarios `#29–#53`, `#32` isolated last). |
| **FULL** | `dovetail-bench --profile full` | 30–60 min | Full `cargo test --release --workspace` + all 30 embedded/SQLite scenarios (`bench_harness --suite all`) + full PG Wire suite (`pgwire_bench --profile full`). Nothing silently skipped. |
| **EXHAUSTIVE** | `dovetail-bench --profile exhaustive` | 60–120+ min | Everything in `FULL` plus `--cancel-reps 10000` (`#53`) and `--ckpt-overlaps 1000` (`#51`). Multi-vCPU scaling, 9-driver matrix, PostgreSQL 18 comparison, and multi-hour soak run via dedicated cloud orchestrators. |
| **SOAK** | `dovetail-bench --profile soak --duration <30m\|2h\|8h\|24h\|48h>` | Configurable | Runs `#48` long-running soak (`--soak-workload fixed\|growing`) with 10s telemetry CSV/JSONL. `8h`, `24h`, and `48h` profiles are never started automatically without explicit approval. |

## 2. Suite & Scenario Shortcuts

```bash
dovetail-bench --suite embedded
dovetail-bench --suite ffi
dovetail-bench --suite pgwire
dovetail-bench --suite sqlite
dovetail-bench --suite postgres --pg-addr 127.0.0.1:5432 --pg-pass <PASS>
dovetail-bench --suite scaling
dovetail-bench --scenario 45
dovetail-bench --affected --dry-run
```

## 3. Smart Git-Diff Regression Selection (`--affected`)

`dovetail-bench --affected` inspects `git diff` (and optionally `--base <REV>`) and automatically selects targeted tests while **always** retaining core correctness checks (`concurrent_write_atomicity`, `pk_uniqueness`, `timestamp_parsing`, `metadata_persistence`, `pg_differential`):

| Changed Module / Pattern | Automatically Selected Suites & Scenarios |
|---|---|
| `dovetail-pgwire` / `wire.rs` / `session.rs` | Protocol compatibility, metadata persistence, differential `#52`, error recovery `#45`, cancellation `#46`/`#53`, pipelining `#38`, binary encoding `#37`, session isolation `#33` |
| `dovetail-txn` / `version_store` / `lock_manager` | `dovetail-txn` tests, lost update & MVCC atomicity, `#40`/`#41`/`#44`/`#45`, embedded `stress` |
| `dovetail-wal` / `checkpoint` / `doublewrite` | `dovetail-wal`, `crash_fuzz_and_security`, `#40`/`#44`/`#51` (cancel during checkpoint), embedded `stress` + `p0` |
| `buffer_pool` / `pager` / allocator (`main.rs`) | `dovetail-storage`, `streaming_and_eviction`, `#31`/`#49`/`#50`, embedded `scale` |
| `dovetail-sql` / `parser` / `exec/` | `dovetail-sql`, `dovetail-db --lib`, `nulls_order_and_correctness`, `#35`/`#36`/`#45`/`#49`/`#50`/`#52`, embedded `core` + `p1` |
| `gin` / `fts` / `json_index` / `dovetail-json` | `dovetail-json`, `dovetail-db --lib`, embedded `core` + `p1` |
| `dovetail-ffi` | `dovetail-ffi` C-ABI suite, embedded `core` |
| `dovetail-common` / `dovetail-storage` / `dovetail-db/src/lib.rs` / `Cargo.toml` | Broadened scope across core, stress, FFI, and PG Wire regression scenarios |

## 4. Windows `WSAEADDRINUSE (10048)` Isolation (`#32`)

In `pgwire_bench`, `#32 Connection Churn` is always scheduled **last** in both `--suite conn` and `--suite all`, records OS TCP socket state (`ESTABLISHED`, `TIME_WAIT`, `LISTENING`, ephemeral ports, open sockets, `addrInUse` count) before/during/after churn, and on Windows `Full` (20,000 connections) splits churn cleanly into two 10,000-connection loopback epochs (`127.0.0.1` + `127.0.0.2`) without modifying any OS TCP registry settings.
