"""End-to-end verification of the DovetailDB Python C-ABI binding (including multi-process locking & encryption)."""

import datetime as dt
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading

sys.path.insert(0, str(Path(__file__).resolve().parent))
import dovetaildb


def cleanup(base: Path) -> None:
    for suffix in ("", ".dtwal", ".lock"):
        p = Path(str(base) + suffix)
        if p.exists():
            p.unlink()


def main() -> None:
    tmp = Path(tempfile.gettempdir())
    db_path = tmp / f"dovetail_py_test_{os.getpid()}.dtdb"
    enc_path = tmp / f"dovetail_py_enc_{os.getpid()}.dtdb"
    cleanup(db_path)
    cleanup(enc_path)

    # 1. Core SQL, SERIAL/DEFAULT/UNIQUE, JSONB GIN, LATERAL, CTEs, BLOBs, Transactions
    with dovetaildb.open(db_path) as db:
        print(f"[Python] Connected to DovetailDB v{db.version()}")
        large = db.query("SELECT $1::bigint, $2::numeric, $3::bigint", [2**63 - 1, 2**70, -(2**63)])
        assert large.rows == [(2**63 - 1, str(2**70), -(2**63))], large.rows
        times = db.query("SELECT TIMESTAMP '2026-06-15 12:34:56.123456', TIMESTAMP '1969-12-31 23:59:59.75'")
        assert times.rows == [(dt.datetime(2026, 6, 15, 12, 34, 56, 123456), dt.datetime(1969, 12, 31, 23, 59, 59, 750000))], times.rows

        # Dates and times go in and come out as what they are in Python.
        east = dt.timezone(dt.timedelta(hours=3))
        values = [
            (dt.date(2026, 12, 29), "date"), (dt.time(23, 59, 58, 7), "time"), (dt.datetime(2026, 12, 29, 1, 2, 3), "timestamp"),
            (dt.datetime(9999, 12, 31, 23, 59, 59, 999999), "timestamp"), (dt.datetime(1, 1, 1), "timestamp"),
            (dt.datetime(2026, 12, 29, 1, 2, 3, 400000, east), "timestamptz"), (dt.timedelta(0), "interval"),
            (dt.timedelta(days=-3, seconds=5, microseconds=6), "interval"), (-dt.timedelta(hours=30, microseconds=1), "interval"), (None, "date"),
        ]
        for value, name in values:
            found = db.query(f"SELECT $1::{name}", [value])[0][0]
            assert found == value and type(found) is type(value), (value, found)
        assert db.query("SELECT now()")[0][0].tzinfo == dt.timezone.utc
        db.exec("SET timezone = 'Asia/Kolkata'")
        found = db.query("SELECT '2026-01-01 00:00:00.5+00'::timestamptz")[0][0]
        assert found == dt.datetime(2026, 1, 1, 0, 0, 0, 500000, dt.timezone.utc) and found.hour == 5, found
        db.exec("RESET timezone")
        texts = ["infinity", "12026-01-01 00:00:00", "0044-03-15 00:00:00 BC"]
        assert [db.query("SELECT $1::timestamp", [t])[0][0] for t in texts] == texts
        assert db.query("SELECT interval '1 month 2 days', time '24:00'").rows == [("1 mon 2 days", "24:00:00")]
        assert db.query("SELECT 1 AS a, 2 AS b WHERE false").columns == ["a", "b"]
        db.exec(
            """
            CREATE TABLE projects (
                id SERIAL PRIMARY KEY,
                slug TEXT UNIQUE,
                stars BIGINT DEFAULT 10,
                payload BLOB,
                meta JSONB
            )
            """
        )
        db.exec("CREATE INDEX idx_meta_gin ON projects USING GIN (meta)")

        big_blob = bytes([i % 251 for i in range(20_000)])
        db.query(
            "INSERT INTO projects (slug, payload, meta) VALUES ($1, $2, $3)",
            ["dovetail", big_blob, {"lang": "rust", "tags": ["wal", "mvcc", "jsonb"]}],
        )

        # Transaction rollback must revert cleanly
        try:
            with db.transaction():
                db.query(
                    "INSERT INTO projects (slug, stars, meta) VALUES ($1, $2, $3)",
                    ["temp_proj", 999, {"lang": "c", "tags": ["tmp"]}],
                )
                raise ValueError("force rollback")
        except ValueError:
            pass

        # After an error nothing of the transaction is kept, also if the program goes on
        def fails(action, text=""):
            try:
                action()
            except dovetaildb.DovetailError as e:
                assert text in str(e), e
                return
            raise AssertionError("no error")

        insert = "INSERT INTO projects (slug) VALUES ($1)"
        db.begin()
        db.query(insert, ["lost_1"])
        fails(lambda: db.query(insert, ["dovetail"]))
        fails(lambda: db.query(insert, ["lost_2"]), "aborted")
        fails(db.commit, "rolled back")
        assert db.query("SELECT count(*) FROM projects")[0][0] == 1

        def overlooks():
            with db.transaction():
                db.query(insert, ["lost_3"])
                fails(lambda: db.exec("SELECT * FROM missing"))

        fails(overlooks, "rolled back")
        assert db.query("SELECT count(*) FROM projects")[0][0] == 1

        # Errors have a code.
        def code_of(action):
            try:
                action()
            except dovetaildb.DovetailError as e:
                return e.sqlstate
            raise AssertionError("no error")

        assert code_of(lambda: db.query(insert, ["dovetail"])) == "23505"
        assert code_of(lambda: db.query("SELECT * FROM missing")) == "42P01"
        assert code_of(lambda: db.exec("SELEC 1")) == "42601"
        assert code_of(lambda: db.query("SELECT 1/0")) == "22012"
        assert code_of(lambda: dovetaildb.open(db_path)) not in (None, "", "00000")

        # Several connections, each with a transaction of its own
        db.exec("CREATE TABLE par (id SERIAL PRIMARY KEY, n INT)")
        with db.connect() as second:
            db.begin()
            db.exec("INSERT INTO par (n) VALUES (-1)")
            assert [c.query("SELECT count(*) FROM par")[0][0] for c in (db, second)] == [1, 0]
            db.rollback()
        fails(lambda: second.exec("SELECT 1"), "closed")

        def work(n):
            with db_of_thread[n] as own:
                for _ in range(50):
                    own.query("INSERT INTO par (n) VALUES ($1)", [n])

        db_of_thread = [db.connect() for _ in range(4)]
        threads = [threading.Thread(target=work, args=(n,)) for n in range(4)]
        [t.start() for t in threads]
        [t.join() for t in threads]
        assert db.query("SELECT count(*), sum(n) FROM par").rows == [(200, "300")] or db.query("SELECT count(*), sum(n) FROM par").rows == [(200, 300)]
        print("  [Python] Dates, error codes and several connections verified!")

        # Transaction commit persists
        with db.transaction():
            db.query(
                "INSERT INTO projects (slug, stars, meta) VALUES ($1, $2, $3)",
                ["sqlite_killer", 500, {"lang": "rust", "tags": ["sql", "btree"]}],
            )

        res = db.query(
            """
            WITH rust_projects AS (
                SELECT id, slug, stars, meta FROM projects WHERE meta @> '{"lang":"rust"}'
            )
            SELECT p.slug, p.stars, t.value AS tag
            FROM rust_projects p
            CROSS JOIN LATERAL jsonb_array_elements_text(p.meta -> 'tags') AS t
            ORDER BY p.slug ASC, tag ASC
            """
        )
        assert len(res) == 5, f"Expected 5 exploded tag rows, got {res.rows}"
        assert res[0] == ("dovetail", 10, "jsonb")
        assert res[4] == ("sqlite_killer", 500, "sql")

        blob_row = db.query("SELECT payload, meta FROM projects WHERE slug = $1", ["dovetail"])
        assert blob_row[0][0] == big_blob
        assert blob_row[0][1]["lang"] == "rust"

        # 2. True OS multi-process file lock test: spawn a child Python process trying to open db_path!
        child_code = (
            f"import sys; sys.path.insert(0, r'{Path(__file__).resolve().parent}'); "
            f"import dovetaildb; "
            f"dovetaildb.open(r'{db_path}')"
        )
        proc = subprocess.run([sys.executable, "-c", child_code], capture_output=True, text=True)
        assert proc.returncode != 0, "Child OS process MUST be blocked by exclusive file lock!"
        print("  [Python] Multi-process OS file lock verified (second process rejected)!")

    # 3. ChaCha20-Poly1305 encrypted DB via Python C-ABI
    key_hex = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
    wrong_hex = "ff" * 32
    with dovetaildb.open(enc_path, encryption_key_hex=key_hex) as edb:
        edb.exec("CREATE TABLE secrets (id SERIAL PRIMARY KEY, note TEXT)")
        edb.query("INSERT INTO secrets (note) VALUES ($1)", ["PYTHON_TOP_SECRET_42"])
        edb.checkpoint()

    # Wrong key must raise DovetailError
    failed = False
    try:
        with dovetaildb.open(enc_path, encryption_key_hex=wrong_hex):
            pass
    except dovetaildb.DovetailError:
        failed = True
    assert failed, "Wrong encryption key must fail!"

    # Correct key reads back secret
    with dovetaildb.open(enc_path, encryption_key_hex=key_hex) as edb:
        rows = edb.query("SELECT note FROM secrets")
        assert rows.rows == [("PYTHON_TOP_SECRET_42",)]
        print("  [Python] ChaCha20-Poly1305 encrypted DB verified!")

    cleanup(db_path)
    cleanup(enc_path)
    print("Python C-ABI binding test PASSED!")


if __name__ == "__main__":
    main()
