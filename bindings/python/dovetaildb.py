"""
DovetailDB Python Binding (Zero external dependencies — stdlib ctypes over native C-ABI).

Usage:
    import dovetaildb

    with dovetaildb.open("app.dtdb") as db:
        db.exec("CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT UNIQUE, meta JSONB)")
        db.query("INSERT INTO users (name, meta) VALUES ($1, $2)", ["Serkan", '{"role":"admin"}'])
        rows = db.query("SELECT id, name, meta FROM users WHERE meta @> $1", ['{"role":"admin"}'])
        for row in rows:
            print(row)
"""

from __future__ import annotations

import ctypes
from ctypes import c_char_p, c_double, c_int, c_int64, c_size_t, c_uint8, c_uint32, c_uint64, c_void_p, POINTER, byref
import datetime as dt
import json
import os
from pathlib import Path
import platform
import re
from typing import Any, Iterable, Iterator, Optional, Sequence


DT_OK = 0
DT_ERR = 1
DT_ROW = 100
DT_DONE = 101

DT_TYPE_NULL = 0
DT_TYPE_BOOL = 1
DT_TYPE_INT64 = 2
DT_TYPE_DOUBLE = 3
DT_TYPE_TEXT = 4
DT_TYPE_BLOB = 5
DT_TYPE_JSONB = 6


class DovetailError(RuntimeError):
    """Raised when a DovetailDB C-ABI call returns an error.

    `sqlstate` has the code of PostgreSQL, such as "23505" for a duplicate key, or None if the error
    does not come from the database.
    """

    def __init__(self, message: str, sqlstate: Optional[str] = None):
        super().__init__(message)
        self.sqlstate = sqlstate


_DATE = re.compile(r"(\d{4})-(\d\d)-(\d\d)")
_TIME = re.compile(r"([01]\d|2[0-3]):(\d\d):(\d\d)(?:\.(\d{1,6}))?")
_ZONE = re.compile(r"([+-])(\d\d)(?::(\d\d))?(?::(\d\d))?")
_INTERVAL = re.compile(r"(?:(-?\d+) days?)? ?(?:([+-]?)(\d+):(\d\d):(\d\d)(?:\.(\d{1,6}))?)?")


def _micros(fraction: Optional[str]) -> int:
    return int((fraction or "").ljust(6, "0"))


def _read_date(text: str) -> Any:
    m = _DATE.fullmatch(text)
    return dt.date(*map(int, m.groups())) if m else text


def _read_time(text: str) -> Any:
    m = _TIME.fullmatch(text)
    return dt.time(int(m[1]), int(m[2]), int(m[3]), _micros(m[4])) if m else text


def _read_timestamp(text: str) -> Any:
    day, time = _DATE.match(text), _TIME.match(text, 11)
    if not day or not time or text[10] != " ":
        return text
    zone = None
    if time.end() < len(text):
        m = _ZONE.fullmatch(text, time.end())
        if not m:
            return text
        offset = dt.timedelta(hours=int(m[2]), minutes=int(m[3] or 0), seconds=int(m[4] or 0))
        zone = dt.timezone(-offset if m[1] == "-" else offset) if offset else dt.timezone.utc
    return dt.datetime(*map(int, day.groups()), int(time[1]), int(time[2]), int(time[3]), _micros(time[4]), zone)


def _read_interval(text: str) -> Any:
    m = _INTERVAL.fullmatch(text)
    if not m:
        return text
    time = dt.timedelta(hours=int(m[3] or 0), minutes=int(m[4] or 0), seconds=int(m[5] or 0), microseconds=_micros(m[6]))
    return dt.timedelta(days=int(m[1] or 0)) + (-time if m[2] == "-" else time)


# By PostgreSQL's number for the type of the column. What Python cannot hold stays text: infinity, years
# after 9999 or before Christ, and intervals with months, which have no fixed length.
_READERS = {1082: _read_date, 1083: _read_time, 1114: _read_timestamp, 1184: _read_timestamp, 1186: _read_interval}


def _default_lib_candidates() -> list[Path]:
    env_path = os.environ.get("DOVETAIL_LIB_PATH")
    candidates: list[Path] = []
    if env_path:
        candidates.append(Path(env_path))

    sys_name = platform.system()
    if sys_name == "Windows":
        lib_name = "dovetail_ffi.dll"
    elif sys_name == "Darwin":
        lib_name = "libdovetail_ffi.dylib"
    else:
        lib_name = "libdovetail_ffi.so"

    repo_root = Path(__file__).resolve().parents[2]
    candidates.extend([
        repo_root / "target" / "release" / lib_name,
        repo_root / "target" / "debug" / lib_name,
        Path(lib_name),
    ])
    return candidates


def _load_library(lib_path: Optional[str | Path] = None) -> ctypes.CDLL:
    paths = [Path(lib_path)] if lib_path else _default_lib_candidates()
    last_err: Optional[Exception] = None
    for p in paths:
        if p.exists() or len(paths) == 1:
            try:
                lib = ctypes.CDLL(str(p))
                _configure_signatures(lib)
                return lib
            except OSError as exc:
                last_err = exc
    raise DovetailError(
        f"Could not locate DovetailDB shared library (tried {[str(p) for p in paths]}): {last_err}"
    )


def _configure_signatures(lib: ctypes.CDLL) -> None:
    lib.dt_version.argtypes = []
    lib.dt_version.restype = c_char_p

    lib.dt_open.argtypes = [c_char_p, POINTER(c_void_p)]
    lib.dt_open.restype = c_int

    lib.dt_open_encrypted.argtypes = [c_char_p, c_char_p, POINTER(c_void_p)]
    lib.dt_open_encrypted.restype = c_int

    lib.dt_open_with_options.argtypes = [c_char_p, c_size_t, c_int, POINTER(c_void_p)]
    lib.dt_open_with_options.restype = c_int

    lib.dt_connect.argtypes = [c_void_p, POINTER(c_void_p)]
    lib.dt_connect.restype = c_int

    lib.dt_close.argtypes = [c_void_p]
    lib.dt_close.restype = c_int

    lib.dt_checkpoint.argtypes = [c_void_p]
    lib.dt_checkpoint.restype = c_int

    lib.dt_last_error.argtypes = [c_void_p]
    lib.dt_last_error.restype = c_char_p

    lib.dt_last_sqlstate.argtypes = [c_void_p]
    lib.dt_last_sqlstate.restype = c_char_p

    lib.dt_begin.argtypes = [c_void_p]
    lib.dt_begin.restype = c_int

    lib.dt_commit.argtypes = [c_void_p]
    lib.dt_commit.restype = c_int

    lib.dt_rollback.argtypes = [c_void_p]
    lib.dt_rollback.restype = c_int

    lib.dt_exec.argtypes = [c_void_p, c_char_p, POINTER(c_uint64)]
    lib.dt_exec.restype = c_int

    lib.dt_prepare.argtypes = [c_void_p, c_char_p, POINTER(c_void_p)]
    lib.dt_prepare.restype = c_int

    lib.dt_bind_null.argtypes = [c_void_p, c_int]
    lib.dt_bind_null.restype = c_int

    lib.dt_bind_bool.argtypes = [c_void_p, c_int, c_int]
    lib.dt_bind_bool.restype = c_int

    lib.dt_bind_int64.argtypes = [c_void_p, c_int, c_int64]
    lib.dt_bind_int64.restype = c_int

    lib.dt_bind_double.argtypes = [c_void_p, c_int, c_double]
    lib.dt_bind_double.restype = c_int

    lib.dt_bind_text.argtypes = [c_void_p, c_int, c_char_p, c_size_t]
    lib.dt_bind_text.restype = c_int

    lib.dt_bind_blob.argtypes = [c_void_p, c_int, POINTER(c_uint8), c_size_t]
    lib.dt_bind_blob.restype = c_int

    lib.dt_step.argtypes = [c_void_p]
    lib.dt_step.restype = c_int

    lib.dt_reset.argtypes = [c_void_p]
    lib.dt_reset.restype = c_int

    lib.dt_finalize.argtypes = [c_void_p]
    lib.dt_finalize.restype = c_int

    lib.dt_column_count.argtypes = [c_void_p]
    lib.dt_column_count.restype = c_int

    lib.dt_column_name.argtypes = [c_void_p, c_int]
    lib.dt_column_name.restype = c_char_p

    lib.dt_column_type.argtypes = [c_void_p, c_int]
    lib.dt_column_type.restype = c_int

    lib.dt_column_type_oid.argtypes = [c_void_p, c_int]
    lib.dt_column_type_oid.restype = c_uint32

    lib.dt_column_is_null.argtypes = [c_void_p, c_int]
    lib.dt_column_is_null.restype = c_int

    lib.dt_column_int64.argtypes = [c_void_p, c_int]
    lib.dt_column_int64.restype = c_int64

    lib.dt_column_double.argtypes = [c_void_p, c_int]
    lib.dt_column_double.restype = c_double

    lib.dt_column_text.argtypes = [c_void_p, c_int, POINTER(c_size_t)]
    lib.dt_column_text.restype = c_void_p

    lib.dt_column_blob.argtypes = [c_void_p, c_int, POINTER(c_size_t)]
    lib.dt_column_blob.restype = c_void_p

    lib.dt_rows_affected.argtypes = [c_void_p]
    lib.dt_rows_affected.restype = c_uint64


class QueryResult:
    """Holds column names, decoded rows, and affected row count from a SQL query."""

    def __init__(self, columns: list[str], rows: list[tuple[Any, ...]], rows_affected: int = 0):
        self.columns = columns
        self.rows = rows
        self.rows_affected = rows_affected

    def __iter__(self) -> Iterator[tuple[Any, ...]]:
        return iter(self.rows)

    def __len__(self) -> int:
        return len(self.rows)

    def __getitem__(self, idx: int) -> tuple[Any, ...]:
        return self.rows[idx]

    def dicts(self) -> list[dict[str, Any]]:
        return [dict(zip(self.columns, row)) for row in self.rows]


class _TransactionCtx:
    def __init__(self, db: Database):
        self._db = db

    def __enter__(self) -> Database:
        self._db.begin()
        return self._db

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        if exc_type is None:
            self._db.commit()
        else:
            self._db.rollback()


class Statement:
    """Reusable prepared SQL statement backed by `dt_stmt*`."""

    def __init__(self, db: Database, handle: c_void_p):
        self._db = db
        self._lib = db._lib
        self._handle: Optional[c_void_p] = handle

    def _bind_params(self, params: Sequence[Any]) -> None:
        assert self._handle is not None
        for idx, val in enumerate(params, start=1):
            if val is None:
                rc = self._lib.dt_bind_null(self._handle, idx)
            elif isinstance(val, bool):
                rc = self._lib.dt_bind_bool(self._handle, idx, 1 if val else 0)
            elif isinstance(val, int) and -(1 << 63) <= val < 1 << 63:
                rc = self._lib.dt_bind_int64(self._handle, idx, val)
            elif isinstance(val, float):
                rc = self._lib.dt_bind_double(self._handle, idx, val)
            elif isinstance(val, (bytes, bytearray, memoryview)):
                raw = bytes(val)
                buf = (c_uint8 * len(raw)).from_buffer_copy(raw) if raw else (c_uint8 * 1)()
                rc = self._lib.dt_bind_blob(self._handle, idx, buf, len(raw))
            elif isinstance(val, (dict, list)):
                encoded = json.dumps(val, separators=(",", ":")).encode("utf-8")
                rc = self._lib.dt_bind_text(self._handle, idx, encoded, len(encoded))
            elif isinstance(val, dt.timedelta):
                encoded = f"{val.days} days {val.seconds} seconds {val.microseconds} microseconds".encode("utf-8")
                rc = self._lib.dt_bind_text(self._handle, idx, encoded, len(encoded))
            else:
                encoded = str(val).encode("utf-8")
                rc = self._lib.dt_bind_text(self._handle, idx, encoded, len(encoded))
            if rc != DT_OK:
                raise DovetailError(f"Failed to bind parameter {idx}")

    def _read_column(self, col_idx: int, reader: Any) -> Any:
        assert self._handle is not None
        if self._lib.dt_column_is_null(self._handle, col_idx):
            return None
        if reader is not None:
            return reader(self._read_text(col_idx))
        ctype = self._lib.dt_column_type(self._handle, col_idx)
        if ctype == DT_TYPE_BOOL:
            return self._lib.dt_column_int64(self._handle, col_idx) != 0
        if ctype == DT_TYPE_INT64:
            return int(self._lib.dt_column_int64(self._handle, col_idx))
        if ctype == DT_TYPE_DOUBLE:
            return float(self._lib.dt_column_double(self._handle, col_idx))
        if ctype == DT_TYPE_BLOB:
            out_len = c_size_t(0)
            ptr = self._lib.dt_column_blob(self._handle, col_idx, byref(out_len))
            if not ptr or out_len.value == 0:
                return b""
            return ctypes.string_at(ptr, out_len.value)
        if ctype in (DT_TYPE_TEXT, DT_TYPE_JSONB):
            text = self._read_text(col_idx)
            if ctype == DT_TYPE_JSONB:
                try:
                    return json.loads(text)
                except json.JSONDecodeError:
                    return text
            return text
        return None

    def _read_text(self, col_idx: int) -> str:
        out_len = c_size_t(0)
        ptr = self._lib.dt_column_text(self._handle, col_idx, byref(out_len))
        return ctypes.string_at(ptr, out_len.value).decode("utf-8") if ptr else ""

    def execute(self, params: Sequence[Any] = ()) -> QueryResult:
        if self._handle is None:
            raise DovetailError("Statement already closed")
        self._lib.dt_reset(self._handle)
        if params:
            self._bind_params(params)

        columns: list[str] = []
        rows: list[tuple[Any, ...]] = []
        readers: list[Any] = []

        while True:
            rc = self._lib.dt_step(self._handle)
            if rc not in (DT_ROW, DT_DONE):
                raise self._db._error()
            # The columns are known also without a row.
            if not columns:
                ncols = self._lib.dt_column_count(self._handle)
                columns = [
                    (self._lib.dt_column_name(self._handle, i) or b"").decode("utf-8")
                    for i in range(ncols)
                ]
                readers = [_READERS.get(self._lib.dt_column_type_oid(self._handle, i)) for i in range(ncols)]
            if rc == DT_DONE:
                break
            rows.append(tuple(self._read_column(i, reader) for i, reader in enumerate(readers)))

        affected = int(self._lib.dt_rows_affected(self._handle))
        return QueryResult(columns, rows, affected)

    def close(self) -> None:
        if self._handle is not None:
            self._lib.dt_finalize(self._handle)
            self._handle = None

    def __enter__(self) -> Statement:
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        self.close()

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass


class Database:
    """High-level Python session over a DovetailDB embedded database (`dt_db*`)."""

    def __init__(
        self,
        path: str | Path,
        *,
        encryption_key_hex: Optional[str] = None,
        buffer_pool_pages: int = 4096,
        sync_full: bool = True,
        lib_path: Optional[str | Path] = None,
    ):
        self._lib = _load_library(lib_path)
        self._handle: Optional[c_void_p] = None
        handle = c_void_p()
        path_bytes = str(path).encode("utf-8")

        if encryption_key_hex is not None:
            rc = self._lib.dt_open_encrypted(
                path_bytes, encryption_key_hex.encode("utf-8"), byref(handle)
            )
        else:
            rc = self._lib.dt_open_with_options(
                path_bytes, buffer_pool_pages, 1 if sync_full else 0, byref(handle)
            )

        if rc != DT_OK or not handle.value:
            error = self._error()
            raise DovetailError(f"Failed to open DovetailDB at '{path}': {error}", error.sqlstate)
        self._handle = handle

    def connect(self) -> Database:
        """Another connection to the same file, with transactions of its own.

        A file can be opened only once. One connection serves one thread at a time, so give every thread
        its own. Each is closed by itself, and the last one closes the file.
        """
        if not self._handle:
            raise DovetailError("Database is closed")
        other = Database.__new__(Database)
        other._lib, other._handle = self._lib, None
        handle = c_void_p()
        if self._lib.dt_connect(self._handle, byref(handle)) != DT_OK:
            raise DovetailError("There is no further connection")
        other._handle = handle
        return other

    def _error(self) -> DovetailError:
        """The last error of the connection, or of opening it."""
        message = (self._lib.dt_last_error(self._handle) or b"").decode("utf-8", errors="replace")
        return DovetailError(message, (self._lib.dt_last_sqlstate(self._handle) or b"").decode("ascii"))

    def version(self) -> str:
        return (self._lib.dt_version() or b"").decode("utf-8")

    def exec(self, sql: str) -> int:
        if not self._handle:
            raise DovetailError("Database is closed")
        affected = c_uint64(0)
        rc = self._lib.dt_exec(self._handle, sql.encode("utf-8"), byref(affected))
        if rc != DT_OK:
            raise self._error()
        return int(affected.value)

    def prepare(self, sql: str) -> Statement:
        if not self._handle:
            raise DovetailError("Database is closed")
        stmt_ptr = c_void_p()
        rc = self._lib.dt_prepare(self._handle, sql.encode("utf-8"), byref(stmt_ptr))
        if rc != DT_OK or not stmt_ptr.value:
            raise self._error()
        return Statement(self, stmt_ptr)

    def query(self, sql: str, params: Sequence[Any] = ()) -> QueryResult:
        with self.prepare(sql) as stmt:
            return stmt.execute(params)

    def begin(self) -> None:
        if not self._handle:
            raise DovetailError("Database is closed")
        if self._lib.dt_begin(self._handle) != DT_OK:
            raise self._error()

    def commit(self) -> None:
        if not self._handle:
            raise DovetailError("Database is closed")
        if self._lib.dt_commit(self._handle) != DT_OK:
            raise self._error()

    def rollback(self) -> None:
        if not self._handle:
            raise DovetailError("Database is closed")
        if self._lib.dt_rollback(self._handle) != DT_OK:
            raise self._error()

    def transaction(self) -> _TransactionCtx:
        return _TransactionCtx(self)

    def checkpoint(self) -> None:
        if not self._handle:
            raise DovetailError("Database is closed")
        if self._lib.dt_checkpoint(self._handle) != DT_OK:
            raise self._error()

    def close(self) -> None:
        if self._handle is not None:
            self._lib.dt_close(self._handle)
            self._handle = None

    def __enter__(self) -> Database:
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        self.close()

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass


def open(
    path: str | Path,
    *,
    encryption_key_hex: Optional[str] = None,
    buffer_pool_pages: int = 4096,
    sync_full: bool = True,
    lib_path: Optional[str | Path] = None,
) -> Database:
    """Opens (or creates) a DovetailDB database file."""
    return Database(
        path,
        encryption_key_hex=encryption_key_hex,
        buffer_pool_pages=buffer_pool_pages,
        sync_full=sync_full,
        lib_path=lib_path,
    )
