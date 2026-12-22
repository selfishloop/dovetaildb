# Cross-Platform PostgreSQL Driver Compatibility Matrix (§12)

- **Git Commit:** `1558138` (`main`)
- **Build Profile:** `--release` (`opt-level=3`, `lto="fat"`, `codegen-units=1`, zero external production deps)
- **Compiler:** `rustc 1.99.0 (b940084d7 2026-09-28)`
- **Linux Host:** GCP `dovetail-bench-linux` (`europe-west4-a`, `n2-standard-4` 4 vCPU / 16 GiB & `n2-standard-8` 8 vCPU / 32 GiB, `150 GB pd-ssd`, Ubuntu 24.04 LTS, PostgreSQL 18.7 (Ubuntu 24.04 x86_64))
- **Windows Host:** Azure `dovetail-bench-windows` (`swedencentral`, `Standard_D4s_v5` 4 vCPU / 16 GiB, Premium SSD, Windows Server 2022, PostgreSQL 18 (Windows Server 2022 x86_64))
- **Cross-Provider Caveat:** Linux (GCP N2) and Windows (Azure Dv5) run on different cloud hardware and storage subsystems; results are presented in separate platform columns and must NOT be interpreted as raw OS kernel benchmarks.

## 1. Metadata Persistence Fix Verification (`INT2`/`INT4`/`FLOAT4`/`OID`, Commit `397388a`)

- Added backwards-compatible `CATALOG_PG_OIDS_MAGIC (0xC5)` block to `TableConstraints` in `crates/dovetail-db/src/lib.rs`, populated directly from the SQL parser (`dovetail-sql`), honored in `pg_catalog.pg_attribute`, preserved across `ALTER TABLE ADD/DROP/RENAME` and `VACUUM`, and hydrated on `PgWireServer::bind`.
- **Regression Test (`crates/dovetail-pgwire/tests/metadata_persistence.rs`):** **PASS** on both Linux x64 and Windows x64 across all 5 stages: (1) immediate `CREATE TABLE`, (2) new session, (3) server restart, (4) full `Database::open` reopen, (5) `ALTER TABLE ADD COLUMN FLOAT4` + `VACUUM` + reopen, plus embedded-created tables opened via PG Wire.
- **Live PostgreSQL 18 Wire Differential (`#52` + `pg_differential.rs`):** **PASS** (`10/10` live PG18 wire traces identical on both Linux & Windows; `13/13` protocol scenarios incl. `TIMESTAMP`/`TIMESTAMPTZ` parity).


## 2. Linux x64 Driver Matrix (vs PostgreSQL 18.7)

# Driver Compatibility Matrix (linux-x86_64)

| Driver | Version | PG 18 | DovetailDB | Parity |
|---|---|---|---|---|
| `psycopg3` | 3.3.10 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `node_pg` | 8.23.1 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `go_pgx` | v5.7.4 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `dotnet_npgsql` | 9.0.5.0 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `tokio_postgres` | 0.7 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `sqlx` | 0.8 | 22/23 (N/A:1, FAIL:0) | 22/23 (N/A:1, FAIL:0) | **100% PARITY** |
| `libpq` | libpq 180007 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `java_jdbc` | 42.7 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `php_pdo_pgsql` | PHP 8.3.6 / pdo_pgsql | 22/23 (N/A:1, FAIL:0) | 22/23 (N/A:1, FAIL:0) | **100% PARITY** |


## 3. Windows x64 Driver Matrix (vs PostgreSQL 18)

> **Honest Status Note:** On Windows, 7/9 drivers (`node_pg`, `go_pgx`, `dotnet_npgsql`, `tokio_postgres`, `sqlx`, `java_jdbc`, `php_pdo_pgsql`) ran live against both PostgreSQL 18 and DovetailDB with **100% parity (0 FAIL)**, including **Java JDBC 42.7 = 23/23 PASS** (confirming TIMESTAMP seconds fix!). `psycopg3` and `libpq` failed to load `libpq.dll` in the Python venv on BOTH PostgreSQL 18 and DovetailDB and are strictly classified **`NOT RUN`** (never `PASS`).


# Driver Compatibility Matrix (windows-amd64)

| Driver | Version | PG 18 | DovetailDB | Parity |
|---|---|---|---|---|
| `psycopg3` | libpq.dll missing in venv | NOT RUN | NOT RUN | **NOT RUN** |
| `node_pg` | 8.23.1 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `go_pgx` | v5.7.4 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `dotnet_npgsql` | 9.0.5.0 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `tokio_postgres` | 0.7 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `sqlx` | 0.8 | 22/23 (N/A:1, FAIL:0) | 22/23 (N/A:1, FAIL:0) | **100% PARITY** |
| `libpq` | libpq.dll missing in venv | NOT RUN | NOT RUN | **NOT RUN** |
| `java_jdbc` | 42.7 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `php_pdo_pgsql` | PHP 8.6.1 / pdo_pgsql | 22/23 (N/A:1, FAIL:0) | 22/23 (N/A:1, FAIL:0) | **100% PARITY** |

