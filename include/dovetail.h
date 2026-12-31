#ifndef DOVETAIL_H
#define DOVETAIL_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Status codes returned by DovetailDB C-ABI functions */
#define DT_OK   0
#define DT_ERR  1
#define DT_ROW  100
#define DT_DONE 101

/* Column value types returned by dt_column_type() */
#define DT_TYPE_NULL   0
#define DT_TYPE_BOOL   1
#define DT_TYPE_INT64  2
#define DT_TYPE_DOUBLE 3
#define DT_TYPE_TEXT   4
#define DT_TYPE_BLOB   5
#define DT_TYPE_JSONB  6

/* Opaque database & prepared statement handles */
typedef struct dt_db dt_db;
typedef struct dt_stmt dt_stmt;

/* Library version string */
const char* dt_version(void);

/* Open / close / checkpoint */
int dt_open(const char* path, dt_db** out_db);
int dt_open_encrypted(const char* path, const char* key_hex, dt_db** out_db);
int dt_open_with_options(
    const char* path,
    size_t buffer_pool_pages,
    int sync_full,
    dt_db** out_db
);
/* Another connection to the database that `db` has open. Each connection has transactions, settings and
 * errors of its own. One connection serves one thread at a time; for work at the same time give every
 * thread its own. A file can be opened only once, so further connections come from here.
 *
 * Every connection is closed with dt_close(), in any order, after its statements are finalized. An open
 * transaction is rolled back, and the last connection closes the file. */
int dt_connect(dt_db* db, dt_db** out_db);
int dt_close(dt_db* db);
int dt_checkpoint(dt_db* db);

/* Last error message (UTF-8 NUL-terminated, valid until next call on `db`), and its SQLSTATE as PostgreSQL
 * has it, such as "23505" for a duplicate key; "00000" without an error.
 * With NULL for `db`: why the last dt_open...() on this thread has failed. */
const char* dt_last_error(dt_db* db);
const char* dt_last_sqlstate(dt_db* db);

/* Transactions on the `db` session. They are READ COMMITTED like in PostgreSQL; for one snapshot run
 * "BEGIN ISOLATION LEVEL REPEATABLE READ" with dt_exec().
 *
 * After an error in a transaction only dt_rollback(), "ROLLBACK" or "ROLLBACK TO SAVEPOINT" are accepted.
 * dt_commit() then rolls back too and returns DT_ERR. */
int dt_begin(dt_db* db);
int dt_commit(dt_db* db);
int dt_rollback(dt_db* db);

/* Ends the current statement of `db`: one that runs, or whose rows are being read with dt_step(). It then
 * fails with DT_ERR and the SQLSTATE "57014". Has no effect if there is none. This is the only function
 * that another thread may call while the connection is in use; it must not be closed meanwhile. */
int dt_cancel(dt_db* db);

/* Execute a single DDL/DML SQL statement directly */
int dt_exec(dt_db* db, const char* sql, uint64_t* out_rows_affected);

/* Prepared statement lifecycle */
int dt_prepare(dt_db* db, const char* sql, dt_stmt** out_stmt);
int dt_bind_null(dt_stmt* stmt, int index_1based);
int dt_bind_bool(dt_stmt* stmt, int index_1based, int val);
int dt_bind_int64(dt_stmt* stmt, int index_1based, int64_t val);
int dt_bind_double(dt_stmt* stmt, int index_1based, double val);
int dt_bind_text(dt_stmt* stmt, int index_1based, const char* utf8, size_t len);
int dt_bind_blob(dt_stmt* stmt, int index_1based, const uint8_t* data, size_t len);
int dt_step(dt_stmt* stmt);
int dt_reset(dt_stmt* stmt);
int dt_finalize(dt_stmt* stmt);

/* Result row inspection (valid while cursor sits on a DT_ROW)
 *
 * TIMESTAMP / TIMESTAMPTZ C-ABI Contract:
 *   - dt_column_type()  returns DT_TYPE_INT64.
 *   - dt_column_int64() returns whole Unix epoch seconds (int64_t, UTC for TIMESTAMPTZ).
 *   - dt_column_double() returns the seconds with their fraction (microseconds), and infinity
 *                       for 'infinity' and '-infinity'.
 *   - dt_column_text()  returns ISO-8601 UTF-8 text ("YYYY-MM-DD HH:MM:SS[.ffffff]" for TIMESTAMP,
 *                       "YYYY-MM-DD HH:MM:SS[.ffffff]+00" for TIMESTAMPTZ).
 */
int dt_column_count(dt_stmt* stmt);
const char* dt_column_name(dt_stmt* stmt, int col_idx);
int dt_column_type(dt_stmt* stmt, int col_idx);
/* The SQL type of the column as PostgreSQL writes it ("numeric(10,2)", "timestamp with time zone",
 * "integer[]") and PostgreSQL's number for it (1700, 1184, 1007). Known after the first dt_step(), also
 * without a row. The text is valid until the next dt_step(). */
const char* dt_column_sql_type(dt_stmt* stmt, int col_idx);
uint32_t dt_column_type_oid(dt_stmt* stmt, int col_idx);
int dt_column_is_null(dt_stmt* stmt, int col_idx);
int64_t dt_column_int64(dt_stmt* stmt, int col_idx);
double dt_column_double(dt_stmt* stmt, int col_idx);
const char* dt_column_text(dt_stmt* stmt, int col_idx, size_t* out_len);
const uint8_t* dt_column_blob(dt_stmt* stmt, int col_idx, size_t* out_len);
uint64_t dt_rows_affected(dt_stmt* stmt);

#ifdef __cplusplus
}
#endif

#endif /* DOVETAIL_H */
