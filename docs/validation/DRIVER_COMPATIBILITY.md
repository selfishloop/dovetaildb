# P0-2 — `#47` Real PostgreSQL Driver Compatibility Matrix (`DRIVER_COMPATIBILITY.md`)

## Metadata
- **Git Commit:** `cee891c` (+ PG Wire & catalog fixes in `crates/dovetail-db/src/exec/{sys.rs,tvf.rs}` and `crates/dovetail-pgwire/src/{lib.rs,wire.rs,session.rs}`)
- **Build Profile:** `--release` (`dovetail-pgwire.exe --password dt_secret`)
- **Hardware / OS:** AMD Ryzen 7 7840HS, 15.3 GiB RAM, `Microsoft Windows NT 10.0.26300.0`, `rustc 1.99.0`
- **PostgreSQL Reference Version:** PostgreSQL `18` (`postgres:18-alpine`, `127.0.0.1:15432`)
- **Raw Driver JSON Outputs:** `docs/validation/raw/drivers_baseline/` and `docs/validation/raw/drivers_after/`

---

## 1. Driver Versions & Differential Summary (Baseline vs After vs PostgreSQL 18)

| Priority | Driver | Version | PG 18 Ref | DovetailDB Baseline | DovetailDB After Fix | Delta | Status |
|---|---|---|---|---:|---:|---:|---|
| **P0** | Python `psycopg3` | `3.3.10` | `23/23` | `23/23`* | **`23/23`** | `0` | **PASS** |
| **P0** | Node.js `pg` | `8.23.1` | `23/23` | `23/23` | **`23/23`** | `0` | **PASS** |
| **P0** | Go `pgx/v5` | `v5.7.4` | `23/23` | `23/23`* | **`23/23`** | `0` | **PASS** |
| **P0** | .NET `Npgsql` | `9.0.5.0` | `23/23` | **`1/23`** | **`23/23`** | **`+22`** | **PASS (FIXED)** |
| **P0** | Rust `tokio-postgres` | `0.7.19` | `23/23` | **`17/23`** | **`23/23`** | **`+6`** | **PASS (FIXED)** |
| **P0** | PostgreSQL `libpq` | `180004` (`18.4`) | `23/23` | `23/23`* | **`23/23`** | `0` | **PASS** |
| **P1** | Rust `sqlx` | `0.8.6` | `22/22` (`1 N/A`) | **`20/22`** (`1 N/A`) | **`22/22`** (`1 N/A`) | **`+2`** | **PASS (FIXED)** |
| **P1** | PostgreSQL `JDBC` | N/A | `NOT RUN` | `NOT RUN` | **`NOT RUN`** | — | `NOT RUN` (`java` not on PATH) |
| **P1** | PHP `PDO_PGSQL` | N/A | `NOT RUN` | `NOT RUN` | **`NOT RUN`** | — | `NOT RUN` (`php` not installed) |
| **P1** | `DBeaver` | `25.3.5` | Manual | Partial manual | **Partial manual** | — | Manual UI verified for metadata/SELECT/JSONB/FTS/PRAGMA; remaining checks `NOT RUN` |

*\*Note: Initial baseline scripts had 3 test-harness typos that failed identically on PG 18 (`psycopg3` helper ordering, `go_pgx` `"0"` vs `"0.000000"` + `CancelRequest` vs ctx-close, `libpq` `command_tuples` str/bytes comparison); corrected identically for both targets without loosening any assertion.*

---

## 2. Full 23-Check × 10-Driver Matrix (After Fixes — Every Executable Cell Differential vs PG 18)

| # | Check | PG 18 | `psycopg3` | `node-pg` | `go-pgx` | `Npgsql` | `tokio-pg` | `libpq` | `sqlx` | `JDBC` | `PHP PDO` | `DBeaver` |
|---:|---|---|---|---|---|---|---|---|---|---|---|---|
| 1 | Connection startup | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | PASS (manual) |
| 2 | Authentication | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | PASS (manual) |
| 3 | `SELECT 1` | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | PASS (manual) |
| 4 | `CREATE TABLE` | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 5 | Parameterized `INSERT` | PASS | PASS | PASS | PASS | **PASS** | **PASS** | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 6 | Prepared statement reuse | PASS | PASS | PASS | PASS | **PASS** | **PASS** | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 7 | `SELECT` & result decoding | PASS | PASS | PASS | PASS | **PASS** | **PASS** | PASS | **PASS** | NOT RUN | NOT RUN | PASS (manual) |
| 8 | `UPDATE` | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 9 | `DELETE` | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 10 | `NULL` handling | PASS | PASS | PASS | PASS | **PASS** | **PASS** | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 11 | UTF-8 & Turkish (`ğüşıöçĞÜŞİÖÇ 🚀`) | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 12 | `INT32`, `INT64`, `FLOAT64`, `BOOLEAN` | PASS | PASS | PASS | PASS | **PASS** | **PASS** | PASS | **PASS** | NOT RUN | NOT RUN | NOT RUN |
| 13 | `NUMERIC` precision & scale | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 14 | `TEXT[]` & `BYTEA` | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 15 | Timestamp | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 16 | `BEGIN` / `COMMIT` | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 17 | `ROLLBACK` | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 18 | Duplicate `PRIMARY KEY` (`23505`) | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 19 | Error recovery | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 20 | Connection pooling | PASS | PASS | PASS | PASS | **PASS** | **PASS** | PASS | PASS | NOT RUN | NOT RUN | NOT RUN |
| 21 | Query cancellation (`57014`) | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | NOT APPLICABLE | NOT RUN | NOT RUN | NOT RUN |
| 22 | Metadata discovery | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | PASS (manual) |
| 23 | Clean disconnect | PASS | PASS | PASS | PASS | **PASS** | PASS | PASS | PASS | NOT RUN | NOT RUN | PASS (manual) |

---

## 3. Root-Cause Fixes Uncovered by Driver Matrix

1. **`.NET Npgsql 9.0` Startup Failure (`1/23 → 23/23`):**
   - **Reproduce:** `NpgsqlConnection.OpenAsync()` failed with `42601: Column 'typ.typreceive' not found`, and after adding `typreceive`, failed with `Subquery expression must be materialized before binding`.
   - **Root Cause:** (a) `pg_catalog.pg_type` in `crates/dovetail-db/src/exec/sys.rs` omitted `typreceive`/`typsend` and `pg_catalog.pg_proc` lacked `array_recv` (OID `2400`). (b) `bind_expr_with_subqueries`, `has_correlated_subquery`, and `substitute_outer_refs_in_subqueries` in `crates/dovetail-db/src/exec/tvf.rs` did not recurse into `Expr::Case`, breaking Npgsql's `CASE WHEN typ.typtype='m' THEN (SELECT rngtypid FROM pg_range WHERE rngmultitypid = typ.oid)`.
   - **Fix:** Populated `typreceive`/`typsend` + standard PG array types in `pg_type` + `array_recv` in `pg_proc`, and added full `Expr::Case` recursion in `tvf.rs`. Added permanent regression test in `crates/dovetail-pgwire/tests/pg_differential.rs`.

2. **Aggregate `Describe` OID Mismatch (`tokio-postgres` check 20 panic):**
   - **Root Cause:** `infer_statement_columns` in `crates/dovetail-pgwire/src/session.rs` defaulted all `Expr::Function` projections (including `COUNT(*)`) to `OID_TEXT (25)`. `tokio-postgres` panicked deserializing `COUNT(*)` into `i64`.
   - **Fix:** Inferred exact OIDs for `COUNT`/`LENGTH` (`OID_INT8`), `AVG`/`BM25_SCORE` (`OID_FLOAT8`), and arg-typed `SUM`/`MIN`/`MAX`/`COALESCE`.

3. **`INTEGER` (`OID_INT4`) vs `BIGINT` (`OID_INT8`) Strict Binary Wire OIDs (`tokio-postgres` `17→23`, `sqlx` `20→22`):**
   - **Root Cause:** DovetailDB stores all integer columns as 64-bit `DataType::Int64` and emitted `OID_INT8 (20)` even for columns declared `INTEGER` / `INT` / `INT4`. Strict binary drivers (`tokio-postgres`, `sqlx`) reject `i32` parameters and fail decoding `OID_INT8` into Rust `i32`.
   - **Fix:** Added a PG Wire server-level `ColOidRegistry` (zero storage format change, zero embedded core overhead) recording declared narrow column OIDs (`OID_INT4`, `OID_INT2`, `OID_FLOAT4`, `OID_OID`) from `CREATE TABLE` DDL, honoring them in `ParameterDescription`, `RowDescription`, and 4-byte/2-byte binary `DataRow` encoding (`encode_pg_value_with_oid`).

## Known Limitations
- **Persistence of narrow OID hints:** `ColOidRegistry` is in-memory per `PgWireServer` instance; after a server restart, pre-existing `INTEGER` tables revert to `OID_INT8` because the embedded catalog only stores `DataType::Int64`.
- **`sqlx` check 21:** `sqlx::PgPool` does not expose PostgreSQL `CancelRequest` tokens directly (marked `NOT APPLICABLE` on both PG 18 and DovetailDB).
- **JDBC / PHP PDO:** Marked `NOT RUN` because `java` and `php` are not installed in this environment.
