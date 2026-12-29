/*
 * DovetailDB Native Node-API (N-API v8) Addon — Zero npm / zero node-gyp dependencies!
 *
 * Resolves stable Node-API v8 symbols directly from the host Node.js binary at load time
 * and bridges JavaScript calls directly to DovetailDB's native C-ABI (`dovetail.h`).
 *
 * Build on Windows (MSVC):
 *   cl.exe /nologo /O2 /LD /I include bindings\nodejs\dovetail_napi.c ^
 *          /Fe:bindings\nodejs\dovetail_node.node target\debug\dovetail_ffi.dll.lib
 */

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#define DT_NAPI_EXPORT __declspec(dllexport)
#else
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include <dlfcn.h>
#define DT_NAPI_EXPORT __attribute__((visibility("default")))
#endif

#include "dovetail.h"

/* Minimal binary-stable Node-API v8 opaque types & constants */
typedef struct napi_env__* napi_env;
typedef struct napi_value__* napi_value;
typedef struct napi_callback_info__* napi_callback_info;
typedef int napi_status;

#define napi_ok 0
#define NAPI_AUTO_LENGTH ((size_t)-1)

typedef enum {
    napi_undefined = 0,
    napi_null = 1,
    napi_boolean = 2,
    napi_number = 3,
    napi_string = 4,
    napi_symbol = 5,
    napi_object = 6,
    napi_function = 7,
    napi_external = 8,
    napi_bigint = 9
} napi_valuetype;

typedef napi_value (*napi_callback)(napi_env env, napi_callback_info info);
typedef void (*napi_finalize)(napi_env env, void* finalize_data, void* finalize_hint);

/* Dynamically resolved Node-API function pointers from host node.exe / node binary */
static napi_status (*p_create_function)(napi_env, const char*, size_t, napi_callback, void*, napi_value*);
static napi_status (*p_set_named_property)(napi_env, napi_value, const char*, napi_value);
static napi_status (*p_get_cb_info)(napi_env, napi_callback_info, size_t*, napi_value*, napi_value*, void**);
static napi_status (*p_throw_error)(napi_env, const char*, const char*);
static napi_status (*p_typeof)(napi_env, napi_value, napi_valuetype*);
static napi_status (*p_get_undefined)(napi_env, napi_value*);
static napi_status (*p_get_null)(napi_env, napi_value*);
static napi_status (*p_get_boolean)(napi_env, int, napi_value*);
static napi_status (*p_get_value_bool)(napi_env, napi_value, int*);
static napi_status (*p_create_int64)(napi_env, int64_t, napi_value*);
static napi_status (*p_create_double)(napi_env, double, napi_value*);
static napi_status (*p_get_value_double)(napi_env, napi_value, double*);
static napi_status (*p_create_string_utf8)(napi_env, const char*, size_t, napi_value*);
static napi_status (*p_get_value_string_utf8)(napi_env, napi_value, char*, size_t, size_t*);
static napi_status (*p_create_external)(napi_env, void*, napi_finalize, void*, napi_value*);
static napi_status (*p_get_value_external)(napi_env, napi_value, void**);
static napi_status (*p_create_object)(napi_env, napi_value*);
static napi_status (*p_create_array_with_length)(napi_env, size_t, napi_value*);
static napi_status (*p_get_array_length)(napi_env, napi_value, uint32_t*);
static napi_status (*p_get_element)(napi_env, napi_value, uint32_t, napi_value*);
static napi_status (*p_set_element)(napi_env, napi_value, uint32_t, napi_value);
static napi_status (*p_is_array)(napi_env, napi_value, int*);
static napi_status (*p_is_buffer)(napi_env, napi_value, int*);
static napi_status (*p_get_buffer_info)(napi_env, napi_value, void**, size_t*);
static napi_status (*p_create_buffer_copy)(napi_env, size_t, const void*, void**, napi_value*);
static napi_status (*p_create_bigint_int64)(napi_env, int64_t, napi_value*);
static napi_status (*p_get_value_bigint_int64)(napi_env, napi_value, int64_t*, bool*);

static void* resolve_napi(const char* name) {
#ifdef _WIN32
    return (void*)GetProcAddress(GetModuleHandleA(NULL), name);
#else
    return dlsym(RTLD_DEFAULT, name);
#endif
}

static int init_napi_symbols(void) {
    if (p_create_function) return 1;
#define LOAD_SYM(var, name) do { *(void**)(&var) = resolve_napi(name); if (!var) return 0; } while (0)
    LOAD_SYM(p_create_function, "napi_create_function");
    LOAD_SYM(p_set_named_property, "napi_set_named_property");
    LOAD_SYM(p_get_cb_info, "napi_get_cb_info");
    LOAD_SYM(p_throw_error, "napi_throw_error");
    LOAD_SYM(p_typeof, "napi_typeof");
    LOAD_SYM(p_get_undefined, "napi_get_undefined");
    LOAD_SYM(p_get_null, "napi_get_null");
    LOAD_SYM(p_get_boolean, "napi_get_boolean");
    LOAD_SYM(p_get_value_bool, "napi_get_value_bool");
    LOAD_SYM(p_create_int64, "napi_create_int64");
    LOAD_SYM(p_create_double, "napi_create_double");
    LOAD_SYM(p_get_value_double, "napi_get_value_double");
    LOAD_SYM(p_create_string_utf8, "napi_create_string_utf8");
    LOAD_SYM(p_get_value_string_utf8, "napi_get_value_string_utf8");
    LOAD_SYM(p_create_external, "napi_create_external");
    LOAD_SYM(p_get_value_external, "napi_get_value_external");
    LOAD_SYM(p_create_object, "napi_create_object");
    LOAD_SYM(p_create_array_with_length, "napi_create_array_with_length");
    LOAD_SYM(p_get_array_length, "napi_get_array_length");
    LOAD_SYM(p_get_element, "napi_get_element");
    LOAD_SYM(p_set_element, "napi_set_element");
    LOAD_SYM(p_is_array, "napi_is_array");
    LOAD_SYM(p_is_buffer, "napi_is_buffer");
    LOAD_SYM(p_get_buffer_info, "napi_get_buffer_info");
    LOAD_SYM(p_create_buffer_copy, "napi_create_buffer_copy");
    LOAD_SYM(p_create_bigint_int64, "napi_create_bigint_int64");
    LOAD_SYM(p_get_value_bigint_int64, "napi_get_value_bigint_int64");
#undef LOAD_SYM
    return 1;
}

typedef struct {
    dt_db* db;
} DbBox;

static void db_box_finalizer(napi_env env, void* data, void* hint) {
    (void)env;
    (void)hint;
    DbBox* box = (DbBox*)data;
    if (box) {
        if (box->db) {
            dt_close(box->db);
            box->db = NULL;
        }
        free(box);
    }
}

static char* js_to_utf8(napi_env env, napi_value val, size_t* out_len) {
    size_t len = 0;
    if (p_get_value_string_utf8(env, val, NULL, 0, &len) != napi_ok) {
        return NULL;
    }
    char* buf = (char*)malloc(len + 1);
    if (!buf) return NULL;
    size_t copied = 0;
    p_get_value_string_utf8(env, val, buf, len + 1, &copied);
    buf[copied] = '\0';
    if (out_len) *out_len = copied;
    return buf;
}

static DbBox* unwrap_db(napi_env env, napi_value val) {
    void* ptr = NULL;
    if (p_get_value_external(env, val, &ptr) != napi_ok || !ptr) {
        p_throw_error(env, NULL, "The database is closed");
        return NULL;
    }
    DbBox* box = (DbBox*)ptr;
    if (!box->db) {
        p_throw_error(env, NULL, "The database is closed");
        return NULL;
    }
    return box;
}

/* Throws the last error of a connection, or of opening one if `db` is NULL. `code` is its SQLSTATE. */
static void throw_last(napi_env env, dt_db* db) {
    p_throw_error(env, dt_last_sqlstate(db), dt_last_error(db));
}

/* A handle for JavaScript, which closes the connection if the program does not. */
static napi_value wrap_db(napi_env env, dt_db* db) {
    DbBox* box = (DbBox*)malloc(sizeof(DbBox));
    if (!box) {
        dt_close(db);
        p_throw_error(env, NULL, "Out of memory");
        return NULL;
    }
    box->db = db;
    napi_value ext = NULL;
    p_create_external(env, box, db_box_finalizer, NULL, &ext);
    return ext;
}

static napi_value fn_version(napi_env env, napi_callback_info info) {
    (void)info;
    napi_value out = NULL;
    const char* ver = dt_version();
    p_create_string_utf8(env, ver, NAPI_AUTO_LENGTH, &out);
    return out;
}

static napi_value fn_open(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value argv[2];
    p_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 1) {
        p_throw_error(env, NULL, "open(path, [keyHex]) requires a path");
        return NULL;
    }
    char* path = js_to_utf8(env, argv[0], NULL);
    if (!path) {
        p_throw_error(env, NULL, "path must be a string");
        return NULL;
    }

    char* key_hex = NULL;
    if (argc >= 2) {
        napi_valuetype t = napi_undefined;
        p_typeof(env, argv[1], &t);
        if (t == napi_string) {
            key_hex = js_to_utf8(env, argv[1], NULL);
        }
    }

    dt_db* db = NULL;
    int rc = key_hex ? dt_open_encrypted(path, key_hex, &db) : dt_open(path, &db);
    free(path);
    if (key_hex) free(key_hex);

    if (rc != DT_OK || !db) {
        throw_last(env, NULL);
        return NULL;
    }
    return wrap_db(env, db);
}

static napi_value fn_connect(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1];
    p_get_cb_info(env, info, &argc, argv, NULL, NULL);
    DbBox* box = argc < 1 ? NULL : unwrap_db(env, argv[0]);
    if (!box) return NULL;
    dt_db* db = NULL;
    if (dt_connect(box->db, &db) != DT_OK) {
        p_throw_error(env, NULL, "There is no further connection");
        return NULL;
    }
    return wrap_db(env, db);
}

static napi_value fn_close(napi_env env, napi_callback_info info) {
    size_t argc = 1;
    napi_value argv[1];
    p_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc >= 1) {
        void* ptr = NULL;
        if (p_get_value_external(env, argv[0], &ptr) == napi_ok && ptr) {
            DbBox* box = (DbBox*)ptr;
            if (box->db) {
                dt_close(box->db);
                box->db = NULL;
            }
        }
    }
    napi_value undef = NULL;
    p_get_undefined(env, &undef);
    return undef;
}

static napi_value fn_simple_db_op(napi_env env, napi_callback_info info, int (*op)(dt_db*)) {
    size_t argc = 1;
    napi_value argv[1];
    p_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 1) {
        p_throw_error(env, NULL, "Missing database handle");
        return NULL;
    }
    DbBox* box = unwrap_db(env, argv[0]);
    if (!box) return NULL;
    if (op(box->db) != DT_OK) {
        throw_last(env, box->db);
        return NULL;
    }
    napi_value undef = NULL;
    p_get_undefined(env, &undef);
    return undef;
}

static napi_value fn_begin(napi_env env, napi_callback_info info) { return fn_simple_db_op(env, info, dt_begin); }
static napi_value fn_commit(napi_env env, napi_callback_info info) { return fn_simple_db_op(env, info, dt_commit); }
static napi_value fn_rollback(napi_env env, napi_callback_info info) { return fn_simple_db_op(env, info, dt_rollback); }
static napi_value fn_checkpoint(napi_env env, napi_callback_info info) { return fn_simple_db_op(env, info, dt_checkpoint); }

static napi_value fn_exec(napi_env env, napi_callback_info info) {
    size_t argc = 2;
    napi_value argv[2];
    p_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 2) {
        p_throw_error(env, NULL, "exec(handle, sql) requires 2 arguments");
        return NULL;
    }
    DbBox* box = unwrap_db(env, argv[0]);
    if (!box) return NULL;
    char* sql = js_to_utf8(env, argv[1], NULL);
    if (!sql) {
        p_throw_error(env, NULL, "sql must be a string");
        return NULL;
    }
    uint64_t affected = 0;
    int rc = dt_exec(box->db, sql, &affected);
    free(sql);
    if (rc != DT_OK) {
        throw_last(env, box->db);
        return NULL;
    }
    napi_value out = NULL;
    p_create_int64(env, (int64_t)affected, &out);
    return out;
}

static napi_value fn_query(napi_env env, napi_callback_info info) {
    size_t argc = 3;
    napi_value argv[3];
    p_get_cb_info(env, info, &argc, argv, NULL, NULL);
    if (argc < 2) {
        p_throw_error(env, NULL, "query(handle, sql, [params]) requires at least 2 arguments");
        return NULL;
    }
    DbBox* box = unwrap_db(env, argv[0]);
    if (!box) return NULL;

    char* sql = js_to_utf8(env, argv[1], NULL);
    if (!sql) {
        p_throw_error(env, NULL, "sql must be a string");
        return NULL;
    }

    dt_stmt* stmt = NULL;
    int rc = dt_prepare(box->db, sql, &stmt);
    free(sql);
    if (rc != DT_OK || !stmt) {
        throw_last(env, box->db);
        return NULL;
    }

    /* Bind optional parameter array */
    if (argc >= 3) {
        int is_arr = 0;
        if (p_is_array(env, argv[2], &is_arr) == napi_ok && is_arr) {
            uint32_t plen = 0;
            p_get_array_length(env, argv[2], &plen);
            for (uint32_t i = 0; i < plen; i++) {
                napi_value pv = NULL;
                p_get_element(env, argv[2], i, &pv);
                napi_valuetype pt = napi_undefined;
                p_typeof(env, pv, &pt);
                int idx = (int)(i + 1);
                int brc = DT_OK;
                int is_buf = 0;
                if (pt == napi_null || pt == napi_undefined) {
                    brc = dt_bind_null(stmt, idx);
                } else if (pt == napi_boolean) {
                    int b = 0;
                    p_get_value_bool(env, pv, &b);
                    brc = dt_bind_bool(stmt, idx, b ? 1 : 0);
                } else if (pt == napi_number) {
                    double d = 0.0;
                    p_get_value_double(env, pv, &d);
                    /* Larger numbers do not fit in an int64_t. */
                    if (d >= -9223372036854775808.0 && d < 9223372036854775808.0 && (double)(int64_t)d == d) {
                        brc = dt_bind_int64(stmt, idx, (int64_t)d);
                    } else {
                        brc = dt_bind_double(stmt, idx, d);
                    }
                } else if (pt == napi_bigint) {
                    int64_t n = 0;
                    bool is_exact = false;
                    p_get_value_bigint_int64(env, pv, &n, &is_exact);
                    if (!is_exact) {
                        dt_finalize(stmt);
                        p_throw_error(env, NULL, "BigInt parameter is out of range for bigint");
                        return NULL;
                    }
                    brc = dt_bind_int64(stmt, idx, n);
                } else if (pt == napi_string) {
                    size_t slen = 0;
                    char* s = js_to_utf8(env, pv, &slen);
                    brc = dt_bind_text(stmt, idx, s ? s : "", slen);
                    free(s);
                } else if (p_is_buffer(env, pv, &is_buf) == napi_ok && is_buf) {
                    void* bdata = NULL;
                    size_t blen = 0;
                    p_get_buffer_info(env, pv, &bdata, &blen);
                    brc = dt_bind_blob(stmt, idx, (const uint8_t*)bdata, blen);
                } else {
                    dt_finalize(stmt);
                    p_throw_error(env, NULL, "Unsupported parameter type in query()");
                    return NULL;
                }
                if (brc != DT_OK) {
                    throw_last(env, box->db);
                    dt_finalize(stmt);
                    return NULL;
                }
            }
        }
    }

    napi_value cols_arr = NULL;
    napi_value types_arr = NULL;
    napi_value rows_arr = NULL;
    p_create_array_with_length(env, 0, &cols_arr);
    p_create_array_with_length(env, 0, &types_arr);
    p_create_array_with_length(env, 0, &rows_arr);

    int ncols = 0;
    uint32_t row_count = 0;
    while (1) {
        int step_rc = dt_step(stmt);
        /* The columns are known also without a row. */
        if (step_rc == DT_ROW || step_rc == DT_DONE) {
            if (ncols == 0) {
                ncols = dt_column_count(stmt);
                p_create_array_with_length(env, (size_t)ncols, &cols_arr);
                p_create_array_with_length(env, (size_t)ncols, &types_arr);
                for (int c = 0; c < ncols; c++) {
                    const char* cname = dt_column_name(stmt, c);
                    napi_value jname = NULL;
                    p_create_string_utf8(env, cname ? cname : "", NAPI_AUTO_LENGTH, &jname);
                    p_set_element(env, cols_arr, (uint32_t)c, jname);

                    napi_value jtype = NULL;
                    p_create_int64(env, (int64_t)dt_column_type_oid(stmt, c), &jtype);
                    p_set_element(env, types_arr, (uint32_t)c, jtype);
                }
            }
        }
        if (step_rc == DT_ROW) {
            napi_value row_arr = NULL;
            p_create_array_with_length(env, (size_t)ncols, &row_arr);
            for (int c = 0; c < ncols; c++) {
                napi_value jval = NULL;
                if (dt_column_is_null(stmt, c)) {
                    p_get_null(env, &jval);
                } else {
                    int ctype = dt_column_type(stmt, c);
                    if (ctype == DT_TYPE_BOOL) {
                        p_get_boolean(env, dt_column_int64(stmt, c) != 0, &jval);
                    } else if (ctype == DT_TYPE_INT64) {
                        /* A number holds integers up to 2^53 exactly, so larger ones become a BigInt.
                         * Times are seconds; only as a double do they have their fraction. */
                        const int64_t MAX_SAFE = 9007199254740991;
                        int64_t n = dt_column_int64(stmt, c);
                        double d = dt_column_double(stmt, c);
                        if (d != (double)n) {
                            p_create_double(env, d, &jval);
                        } else if (n > MAX_SAFE || n < -MAX_SAFE) {
                            p_create_bigint_int64(env, n, &jval);
                        } else {
                            p_create_int64(env, n, &jval);
                        }
                    } else if (ctype == DT_TYPE_DOUBLE) {
                        p_create_double(env, dt_column_double(stmt, c), &jval);
                    } else if (ctype == DT_TYPE_BLOB) {
                        size_t blen = 0;
                        const uint8_t* bptr = dt_column_blob(stmt, c, &blen);
                        void* out_data = NULL;
                        p_create_buffer_copy(env, blen, bptr, &out_data, &jval);
                    } else {
                        size_t slen = 0;
                        const char* sptr = dt_column_text(stmt, c, &slen);
                        p_create_string_utf8(env, sptr ? sptr : "", slen, &jval);
                    }
                }
                p_set_element(env, row_arr, (uint32_t)c, jval);
            }
            p_set_element(env, rows_arr, row_count++, row_arr);
        } else if (step_rc == DT_DONE) {
            break;
        } else {
            throw_last(env, box->db);
            dt_finalize(stmt);
            return NULL;
        }
    }

    uint64_t affected = dt_rows_affected(stmt);
    dt_finalize(stmt);

    napi_value result = NULL;
    napi_value jaff = NULL;
    p_create_object(env, &result);
    p_create_int64(env, (int64_t)affected, &jaff);
    p_set_named_property(env, result, "columns", cols_arr);
    p_set_named_property(env, result, "types", types_arr);
    p_set_named_property(env, result, "rows", rows_arr);
    p_set_named_property(env, result, "rowsAffected", jaff);
    return result;
}

static void export_fn(napi_env env, napi_value exports, const char* name, napi_callback cb) {
    napi_value fn = NULL;
    p_create_function(env, name, NAPI_AUTO_LENGTH, cb, NULL, &fn);
    p_set_named_property(env, exports, name, fn);
}

DT_NAPI_EXPORT napi_value napi_register_module_v1(napi_env env, napi_value exports) {
    if (!init_napi_symbols()) {
        return NULL;
    }
    export_fn(env, exports, "version", fn_version);
    export_fn(env, exports, "open", fn_open);
    export_fn(env, exports, "connect", fn_connect);
    export_fn(env, exports, "close", fn_close);
    export_fn(env, exports, "begin", fn_begin);
    export_fn(env, exports, "commit", fn_commit);
    export_fn(env, exports, "rollback", fn_rollback);
    export_fn(env, exports, "checkpoint", fn_checkpoint);
    export_fn(env, exports, "exec", fn_exec);
    export_fn(env, exports, "query", fn_query);
    return exports;
}
