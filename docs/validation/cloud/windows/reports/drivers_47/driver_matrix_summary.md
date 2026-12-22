# Driver Compatibility Matrix (windows-amd64)

| Driver | Version | PG 18 | DovetailDB | Parity |
|---|---|---|---|---|
| `psycopg3` | ERROR | 0/0 (N/A:0, FAIL:0) | 0/0 (N/A:0, FAIL:0) | **100% PARITY** |
| `node_pg` | 8.23.1 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `go_pgx` | v5.7.4 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `dotnet_npgsql` | 9.0.5.0 | 23/23 (N/A:0, FAIL:0) | 23/23 (N/A:0, FAIL:0) | **100% PARITY** |
| `tokio_postgres` | ERROR | 23/23 (N/A:0, FAIL:0) | 0/0 (N/A:0, FAIL:0) | **DIFF** |
| `sqlx` | 0.8 | 22/23 (N/A:1, FAIL:0) | 21/23 (N/A:1, FAIL:1) | **DIFF** |
| `libpq` | ERROR | 0/0 (N/A:0, FAIL:0) | 0/0 (N/A:0, FAIL:0) | **100% PARITY** |
| `java_jdbc` | 42.7 | 23/23 (N/A:0, FAIL:0) | 18/23 (N/A:0, FAIL:5) | **DIFF** |
| `php_pdo_pgsql` | PHP 8.6.1 / pdo_pgsql | 22/23 (N/A:1, FAIL:0) | 20/23 (N/A:1, FAIL:2) | **DIFF** |
