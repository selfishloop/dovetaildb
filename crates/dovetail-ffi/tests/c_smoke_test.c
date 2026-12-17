#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "dovetail.h"

int main(void) {
    printf("Testing DovetailDB C-ABI v%s...\n", dt_version());

    dt_db* db = NULL;
    const char* path = "target\\c_abi_smoke.dtdb";
    remove(path);
    remove("target\\c_abi_smoke.dtdb.dtwal");

    assert(dt_open(path, &db) == DT_OK);
    assert(db != NULL);

    uint64_t affected = 0;
    assert(dt_exec(db, "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)", &affected) == DT_OK);
    assert(dt_exec(db, "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, total INTEGER NOT NULL, meta JSONB NOT NULL)", &affected) == DT_OK);
    assert(dt_exec(db, "CREATE TABLE files (id INTEGER PRIMARY KEY, payload BLOB NOT NULL)", &affected) == DT_OK);

    assert(dt_exec(db, "INSERT INTO users VALUES (1, 'Serkan'), (2, 'Deniz')", &affected) == DT_OK);
    assert(affected == 2);

    /* Test C-ABI Transactions: dt_begin -> INSERT -> dt_rollback -> verify reverted! */
    assert(dt_begin(db) == DT_OK);
    assert(dt_exec(db, "INSERT INTO users VALUES (99, 'GhostUser')", &affected) == DT_OK);
    assert(dt_rollback(db) == DT_OK);

    dt_stmt* check_ghost = NULL;
    assert(dt_prepare(db, "SELECT id FROM users WHERE id = 99", &check_ghost) == DT_OK);
    assert(dt_step(check_ghost) == DT_DONE);
    assert(dt_finalize(check_ghost) == DT_OK);

    /* Test C-ABI Transaction COMMIT + 64KB Overflow BLOB via dt_bind_blob / dt_column_blob! */
    const size_t blob_size = 64 * 1024;
    uint8_t* blob_in = (uint8_t*)malloc(blob_size);
    assert(blob_in != NULL);
    for (size_t i = 0; i < blob_size; i++) {
        blob_in[i] = (uint8_t)((i * 13 + 7) & 0xFF);
    }

    assert(dt_begin(db) == DT_OK);
    dt_stmt* ins_blob = NULL;
    assert(dt_prepare(db, "INSERT INTO files VALUES (1, $1)", &ins_blob) == DT_OK);
    assert(dt_bind_blob(ins_blob, 1, blob_in, blob_size) == DT_OK);
    assert(dt_step(ins_blob) == DT_DONE);
    assert(dt_finalize(ins_blob) == DT_OK);
    assert(dt_commit(db) == DT_OK);

    dt_stmt* sel_blob = NULL;
    assert(dt_prepare(db, "SELECT payload FROM files WHERE id = 1", &sel_blob) == DT_OK);
    assert(dt_step(sel_blob) == DT_ROW);
    size_t got_len = 0;
    const uint8_t* got_blob = dt_column_blob(sel_blob, 0, &got_len);
    assert(got_len == blob_size);
    assert(memcmp(got_blob, blob_in, blob_size) == 0);
    assert(dt_finalize(sel_blob) == DT_OK);
    free(blob_in);
    printf("  [C-ABI] 64KB Overflow BLOB + dt_begin/rollback/commit verified!\n");

    assert(dt_exec(db,
        "INSERT INTO orders VALUES "
        "(10, 1, 500, '{\"city\":\"Istanbul\",\"tags\":[\"vip\",\"fast\"]}'), "
        "(11, 1, 250, '{\"city\":\"Istanbul\",\"tags\":[\"standard\"]}'), "
        "(12, 2, 900, '{\"city\":\"Ankara\",\"tags\":[\"vip\"]}')",
        &affected) == DT_OK);
    assert(affected == 3);

    assert(dt_exec(db, "CREATE INDEX idx_meta_gin ON orders USING GIN (meta)", NULL) == DT_OK);

    /* Prepared JOIN + GIN JSONB containment query with bound parameter $1! */
    dt_stmt* stmt = NULL;
    const char* sql =
        "SELECT u.name, SUM(o.total) AS sum_total, o.meta ->> 'city' AS city "
        "FROM users u INNER JOIN orders o ON u.id = o.user_id "
        "WHERE o.meta @> $1 "
        "GROUP BY u.name, o.meta ->> 'city' "
        "ORDER BY sum_total DESC";
    assert(dt_prepare(db, sql, &stmt) == DT_OK);

    const char* probe = "{\"tags\":[\"vip\"]}";
    assert(dt_bind_text(stmt, 1, probe, strlen(probe)) == DT_OK);

    int rows = 0;
    while (dt_step(stmt) == DT_ROW) {
        size_t name_len = 0, city_len = 0;
        const char* name = dt_column_text(stmt, 0, &name_len);
        int64_t sum_total = dt_column_int64(stmt, 1);
        const char* city = dt_column_text(stmt, 2, &city_len);
        printf("  [C-ABI Row %d] name=%.*s, sum_total=%lld, city=%.*s\n",
               rows, (int)name_len, name, (long long)sum_total, (int)city_len, city);
        if (rows == 0) {
            assert(strcmp(name, "Deniz") == 0);
            assert(sum_total == 900);
            assert(strcmp(city, "Ankara") == 0);
        } else if (rows == 1) {
            assert(strcmp(name, "Serkan") == 0);
            assert(sum_total == 500);
            assert(strcmp(city, "Istanbul") == 0);
        }
        rows++;
    }
    assert(rows == 2);

    assert(dt_finalize(stmt) == DT_OK);
    assert(dt_checkpoint(db) == DT_OK);
    assert(dt_close(db) == DT_OK);

    remove(path);
    remove("target\\c_abi_smoke.dtdb.dtwal");
    printf("C-ABI native integration test PASSED!\n");
    return 0;
}
