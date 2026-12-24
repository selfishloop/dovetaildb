"""Writes tests/sql/calls_*.txt: calls of every function, operator, cast, aggregate and window function
with ordinary values, limits and NULL. PostgreSQL says which there are (signatures.txt) and gives the
expected results (DOVETAIL_SQL_RECORD=1, see crates/dovetail-pgwire/tests/sql_conformance.rs).

signatures.txt has lines `F|name|kind|returns a set|volatility|variadic type|defaults|arguments|result`,
`O|operator|left|right|result` and `C|from|to|context`.
"""
import pathlib
import random
import re
import zlib

HERE = pathlib.Path(__file__).parent
OUT = HERE.parent.parent / "crates/dovetail-pgwire/tests/sql"
MAX_CASES = 26

POOLS = {
    "boolean": ["true", "false"],
    "smallint": ["7", "0", "-3", "1", "32767", "-32768"],
    "integer": ["5", "0", "-3", "1", "12", "2147483647", "-2147483648"],
    "bigint": ["42", "0", "-7", "1", "9223372036854775807", "-9223372036854775808"],
    "real": ["1.5", "0", "-2.25", "0.1", "1e30", "'NaN'", "'Infinity'"],
    "double precision": ["0.5", "0", "-1.25", "1", "2.5", "1e300", "'NaN'", "'Infinity'", "'-Infinity'"],
    "numeric": ["12.345", "0", "-7.50", "1", "2.5", "99999999999999999999.99", "0.000001", "100"],
    "text": ["'Hello World'", "''", "'abc'", "'  İstanbul ığüşöç '", "'a,b,,c'", "'日本'", "'12'", "'%_\\'"],
    "character varying": ["'Hello'", "''", "'ığ'"],
    "name": ["'abc'", "''"],
    "bytea": ["'\\x68656c6c6f'", "'\\x'", "'\\x00ff10'"],
    "date": ["'2024-02-29'", "'1999-12-31'", "'2026-07-15'", "'0044-03-15 BC'", "'infinity'"],
    "time without time zone": ["'10:20:30.123456'", "'00:00'", "'23:59:59.999999'"],
    "timestamp without time zone": ["'2024-02-29 13:14:15.678901'", "'2000-01-01'", "'1969-12-31 23:59:59'", "'infinity'"],
    "timestamp with time zone": ["'2024-02-29 13:14:15.678901+00'", "'2000-01-01 00:00+03'", "'1969-12-31 23:59:59+00'", "'-infinity'"],
    "interval": ["'1 year 2 mons 3 days 04:05:06.789'", "'0'", "'-1 day'", "'36:00:00'", "'1 mon -1 day'"],
    "uuid": ["'0190163d-8694-739b-aea5-966c26f8ad91'", "'00000000-0000-0000-0000-000000000000'", "'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'"],
    "json": ["'{\"a\": 1, \"b\": [1, null, \"x\"], \"a\": 2}'", "'[1, \"iki\", null, {\"c\": 3.50}]'", "'5'", "'null'", "'{}'"],
    "jsonb": ["'{\"a\": 1, \"b\": [1, null, \"x\"], \"c\": {\"d\": true}}'", "'[1, \"iki\", null, {\"c\": 3.50}]'", "'\"s\"'", "'null'", "'[]'"],
    "jsonpath": ["'$.a'", "'$[*]'", "'$.b[1 to 2]'", "'$.**.c'", "'$.a > 0'"],
    "text[]": ["'{a,b,NULL,c}'", "'{}'", "'{\"x y\",\"\"}'", "'{{a,1},{b,2}}'"],
    "integer[]": ["'{3,1,2}'", "'{}'", "'{1,NULL,3}'", "'{{1,2},{3,4}}'"],
}
# Arguments that need a meaning, by function and position.
SPECIAL = {
    ("date_trunc", 0): ["'month'", "'hour'", "'week'", "'quarter'", "'decade'", "'millennium'", "'milliseconds'", "'nonsense'"],
    ("date_part", 0): ["'year'", "'dow'", "'isodow'", "'doy'", "'week'", "'isoyear'", "'epoch'", "'quarter'", "'century'", "'julian'", "'hour'", "'second'", "'microseconds'", "'timezone'", "'nonsense'"],
    ("encode", 1): ["'hex'", "'base64'", "'escape'", "'nonsense'"],
    ("decode", 0): ["'68656c'", "'aGVsbG8='", "'zz'", "'\\\\000a'"],
    ("decode", 1): ["'hex'", "'base64'", "'escape'", "'nonsense'"],
    ("convert_from", 1): ["'UTF8'", "'LATIN1'", "'nonsense'"],
    ("convert_to", 1): ["'UTF8'", "'LATIN1'", "'nonsense'"],
    ("timezone", 0): ["'UTC'", "'Europe/Istanbul'", "'America/New_York'", "'+03'", "'nonsense'"],
    ("normalize", 1): ["'NFC'", "'NFD'", "'NFKC'", "'NFKD'"],
    ("format", 0): ["'%s-%I-%L'", "'%2$s %1$s'", "'%10s|'", "'%-6s|%%'", "'%'"],
    ("to_number", 0): ["'12,454.8-'", "'1234.5'", "'  -7'", "'abc'"],
    ("to_number", 1): ["'99G999D9S'", "'9999.99'", "'S999'", "'999'"],
    ("to_date", 0): ["'2024-02-29'", "'29 Feb 2024'", "'2024-02-30'", "''"],
    ("to_date", 1): ["'YYYY-MM-DD'", "'DD Mon YYYY'", "'YYYYMMDD'"],
    ("to_timestamp", 0): None,
    ("make_date", 0): ["2024", "-44", "0"],
    ("make_date", 1): ["2", "13", "0"],
    ("make_date", 2): ["29", "30", "1"],
    ("make_timestamp", 0): ["2024", "0"], ("make_timestamp", 1): ["2", "13"], ("make_timestamp", 2): ["29", "30"],
    ("make_timestamp", 3): ["13", "24"], ("make_timestamp", 4): ["14", "60"], ("make_timestamp", 5): ["15.678", "60", "-1"],
    ("make_timestamptz", 0): ["2024", "0"], ("make_timestamptz", 1): ["2", "13"], ("make_timestamptz", 2): ["29", "30"],
    ("make_timestamptz", 3): ["13", "24"], ("make_timestamptz", 4): ["14", "60"], ("make_timestamptz", 5): ["15.678", "60"],
    ("make_timestamptz", 6): ["'UTC'", "'+03'", "'Europe/Istanbul'", "'nonsense'"],
    ("make_time", 0): ["13", "24", "-1"], ("make_time", 1): ["14", "60"], ("make_time", 2): ["15.5", "60", "-1"],
    ("repeat", 1): ["3", "0", "-1"], ("lpad", 1): ["8", "3", "0", "-1"], ("rpad", 1): ["8", "3", "0", "-1"],
    ("chr", 0): ["65", "0", "304", "128512", "55296", "-1"],
    ("unistr", 0): ["'d\\0061t\\+000061'", "'\\u0131'", "'plain'", "'\\zz'"],
    ("factorial", 0): ["5", "0", "25", "-1"],
    ("power", 1): ["2", "0", "-1", "0.5", "3"], ("pow", 1): ["2", "0", "-1", "0.5", "3"],
    ("exp", 0): ["1", "0", "-2.5", "10"],
    ("generate_series", 2): None, ("array_fill", 1): ["'{3}'", "'{2,2}'", "'{}'", "'{0}'"], ("array_fill", 2): ["'{2}'", "'{1,5}'"],
    ("json_populate_record", 0): ["NULL::x"], ("jsonb_populate_record", 0): ["NULL::x"],
    ("json_populate_recordset", 0): ["NULL::x"], ("jsonb_populate_recordset", 0): ["NULL::x"], ("jsonb_populate_record_valid", 0): ["NULL::x"],
    ("to_regclass", 0): ["'x'", "'nothing'", "'public.x'", "'pg_class'"], ("to_regtype", 0): ["'integer'", "'nothing'", "'text[]'"],
    ("to_regnamespace", 0): ["'public'", "'nothing'"], ("to_regrole", 0): ["'nobody_here'"],
    ("quote_ident", 0): ["'abc'", "'Abc d'", "'select'", "'a\"b'", "''"],
    ("sign", 0): None, ("split_part", 1): ["','", "''", "'l'"], ("split_part", 2): ["1", "2", "-1", "0", "9"],
    ("string_to_array", 1): ["','", "''", "' '"], ("string_to_table", 1): ["','", "''", "' '"],
    ("jsonb_set", 1): ["'{b,0}'", "'{z}'", "'{c,d}'", "'{}'"], ("jsonb_insert", 1): ["'{b,0}'", "'{z}'", "'{b,-1}'"],
    ("jsonb_set_lax", 1): ["'{b,0}'", "'{z}'"], ("jsonb_set_lax", 4): ["'use_json_null'", "'delete_key'", "'return_target'", "'raise_exception'"],
    ("uuid_extract_version", 0): None, ("like_escape", 1): ["'\\'", "'#'", "'ab'"], ("similar_to_escape", 1): ["'\\'", "'#'"],
    ("parse_ident", 0): ["'a.\"B c\".d'", "'1x'", "'x y'"], ("trim_array", 1): ["1", "0", "9", "-1"],
    ("width_bucket", 2): ["10", "20"], ("current_schemas", 0): ["true", "false"],
    ("date_bin", 0): ["'15 minutes'", "'1 day'", "'0'", "'1 month'"], ("get_byte", 1): ["0", "1", "99", "-1"], ("get_bit", 1): ["0", "9", "999"],
    ("set_byte", 1): ["0", "99"], ("set_bit", 1): ["0", "999"], ("set_bit", 2): ["0", "1", "2"],
}
for f in ("regexp_match", "regexp_matches", "regexp_replace", "regexp_split_to_array", "regexp_split_to_table", "regexp_count", "regexp_instr", "regexp_like", "regexp_substr"):
    SPECIAL[f, 0] = ["'foobarbequebaz'", "'aAbB 12 ığ'", "''"]
    SPECIAL[f, 1] = ["'(b..)(b..)?'", "'[a-c]+'", "'\\d+'", "'^x*'", "'('", "'(?i)A'"]
    if f != "regexp_replace" and f in ("regexp_match", "regexp_matches", "regexp_split_to_array", "regexp_split_to_table", "regexp_like"):
        SPECIAL[f, 2] = ["'g'", "'i'", "'x'", "'?'"]
SPECIAL["regexp_replace", 2] = ["'<\\1>'", "'[\\&]'", "''"]
SPECIAL["regexp_replace", 3] = None
for f in ("ltrim", "rtrim", "btrim"):
    SPECIAL[f, 1] = ["' dH'", "''", "'abc'"]
DATE_FORMATS = ["'YYYY-MM-DD HH24:MI:SS.US'", "'FMDay, FMDDth FMMonth YYYY'", "'Dy Mon DD HH12:MI:SS AM'", "'IYYY-IW-ID Q J'", "'\"x\"YYFMMM CC'"]
NUMBER_FORMATS = ["'FM999,999.00'", "'S0999'", "'9.99EEEE'", "'RN'", "'999PR'", "'L99D9'"]

SKIP = re.compile(
    r"send$|recv$|out$|cmp$|_cmp_|larger$|smaller$|accum|_inv$|combine|typmod|^bt|^gin|^brin|support|transfn|finalfn|statefunc"
    r"|^(int[248]|numeric|float[48]|interval|text|bool|date|time\w*|uuid|jsonb|bytea|name)_(avg|sum|inc|hash|regr|corr|var|std|covar|poly|serial|deserial)"
    r"|_hash$|hash_extended$|^hash(?!textextended|text$)|^pg_|^lo_|^loread|xml|^has_|^binary_upgrade|^currtid|validator|handler|^spg|^gist|^float8_|^int\d(inc|dec|sum)|^int\w*_sum"
    r"|^RI_|^d(exp|log1|log10|round|trunc)$|^numeric_|^textlen$|in_range|subdiff|trigger|unique_key|^ts_|^txid|current_query"
    r"|^inet_|^version$|getdatabase|getpgusername|system_user|session_user|current_user|current_database|row_security"
)
VOLATILE = {"now", "statement_timestamp", "transaction_timestamp", "age/1", "setseed", "set_config", "lastval", "current_setting"}
# These are written `f(x)` only as casts or not at all.
AS_CAST = {"bool", "int2", "int4", "int8", "float4", "float8", "numeric", "text", "bytea", "date", "time", "timestamp", "timestamptz", "interval",
           "name", "varchar", "bpchar", "char", "bit", "oid", "money", "point", "regclass", "timetz"}
KEYWORD = {"overlaps", "position", "overlay", "extract"}


def rng(text):
    return random.Random(zlib.crc32(text.encode()))


def literal(value, ty):
    return value if "::" in value else f"{value}::{ty}" if value.startswith("'") or value.startswith("-") is False else f"({value})::{ty}"


SERIES = {
    "integer": (["1", "0", "5"], ["5", "1", "-3"], ["2", "-1", "0"]), "bigint": (["1", "0", "5"], ["5", "1", "-3"], ["2", "-1", "0"]),
    "numeric": (["1", "0.5", "5"], ["3", "'NaN'", "-1.5"], ["0.7", "-1", "0"]),
    "timestamp without time zone": (["'2024-01-30'", "'2024-03-01'"], ["'2024-03-31'", "'2024-01-01'"], []),
    "timestamp with time zone": (["'2024-01-30 00:00+00'", "'2024-03-01 00:00+00'"], ["'2024-03-31 00:00+00'", "'2024-01-01 00:00+00'"], []),
    "interval": ([], [], ["'1 mon'", "'-10 days'", "'0'", "'1 day 12:00'"]), "text": ([], [], ["'1 mon'"]),
}


def pool(name, i, ty):
    if name == "generate_series":
        return SERIES[ty][i] if i < 3 else ["'UTC'"]
    special = SPECIAL.get((name, i))
    if name == "to_char" and i == 1:
        return DATE_FORMATS + NUMBER_FORMATS
    return special or POOLS[ty]


def combinations(name, types, null_too=True):
    """Ordinary values, then every other value of each argument, NULL for each and some mixtures."""
    pools = [pool(name, i, ty) for i, ty in enumerate(types)]
    out = [[p[0] for p in pools]]
    for step in range(1, max((len(p) for p in pools), default=0)):
        for i, p in enumerate(pools):
            if step < len(p):
                out.append([p[step] if j == i else q[0] for j, q in enumerate(pools)])
    if null_too:
        out[1:1] = [["NULL" if j == i else q[0] for j, q in enumerate(pools)] for i in range(len(types))]
    mix = rng(name + ",".join(types))
    if len(types) > 1:
        out += [[mix.choice(p) for p in pools] for _ in range(8)]
    seen, unique = set(), []
    for args in out:
        if tuple(args) not in seen:
            seen.add(tuple(args))
            unique.append(args)
    return unique[:MAX_CASES]


def concrete(types):
    """Types for the polymorphic ones: once with integers, once with text."""
    poly = {"anyelement", "anyarray", "anynonarray", "anycompatible", "anycompatiblearray", '"any"'}
    if not poly & set(types):
        return [types]
    result = []
    for item in ("integer", "text"):
        result.append([f"{item}[]" if t.endswith("array") and t != "anynonarray" else item if t in poly else t for t in types])
    return result


def functions(lines):
    out = []
    for name, kind, is_set, volatility, variadic, defaults, args, ret in sorted(l for l in lines if l[1] == "f"):
        types = args.split(",") if args else []
        if SKIP.search(name) or name in VOLATILE or volatility == "v" or name in AS_CAST or name in KEYWORD:
            continue
        if ret in ("trigger", "internal", "cstring") or any(t not in POOLS and "any" not in t for t in types):
            continue
        out.append(f"\n# {name}({args})")
        for chosen in concrete(types):
            if ret == "record" and name.endswith(("to_record", "to_recordset")):
                tail = " AS r(a int, b text)"
            else:
                tail = ""
            for values in combinations(name, chosen):
                call = ", ".join(literal(v, t) for v, t in zip(values, chosen))
                if variadic != "-" and values and variadic != '"any"':
                    call = ", ".join([literal(v, t) for v, t in zip(values[:-1], chosen)] + ["VARIADIC " + literal(values[-1], chosen[-1])])
                sql = f"SELECT * FROM {name}({call}){tail}" if is_set == "t" or tail or ret in ("record", "anyelement") and "populate" in name else f"SELECT {name}({call})"
                out.append(sql)
    return out


def operators(lines):
    out = []
    for operator, left, right, _ in sorted(set(lines)):
        if operator.startswith("~") and operator.endswith("~") and operator != "~~" or operator in ("*<", "*="):
            continue
        types = [t for t in (left, right) if t]
        for chosen in concrete(types):
            if any(t not in POOLS for t in chosen):
                continue
            out.append(f"\n# {left} {operator} {right}")
            for values in combinations(operator, chosen)[:16]:
                parts = [literal(v, t) for v, t in zip(values, chosen)]
                out.append(f"SELECT {parts[0]} {operator} {parts[1]}" if left else f"SELECT {operator} {parts[0]}")
    return out


def casts():
    """Every pair of types, also those that PostgreSQL refuses."""
    out = []
    for source, values in POOLS.items():
        for target in POOLS:
            if source == target:
                continue
            out.append(f"\n# {source} to {target}")
            out += [f"SELECT {literal(v, source)}::{target}" for v in values]
            out.append(f"SELECT NULL::{source}::{target}")
    for target, texts in {
        "integer": ["' 12 '", "'1.5'", "'0x1F'", "'1_000'", "'abc'", "'2147483648'", "'+7'"],
        "numeric(5,2)": ["'123.456'", "'999.995'", "'-0.005'", "'NaN'"], "varchar(3)": ["'abcdef'", "'ab'"], "char(4)": ["'ab'", "'abcdef'"],
        "boolean": ["'yes'", "'off'", "'t'", "'maybe'", "'1'"], "double precision": ["'1e400'", "'inf'", "' 2 '", "'1e-400'"],
        "timestamp(2)": ["'2024-01-01 10:20:30.129'", "'2024-13-01'"], "time(0)": ["'10:20:30.5'", "'24:00'", "'25:00'"],
        "interval": ["'1 year 5 days'", "'P1Y2M3DT4H5M6S'", "'2 weeks ago'", "'1.5 days'", "'abc'"], "date": ["'20240229'", "'Feb 29 2024'", "'2023-02-29'"],
        "uuid": ["'A0EEBC999C0B4EF8BB6D6BB9BD380A11'", "'x'"], "jsonb": ["'{\"a\":1e2}'", "'{a:1}'", "'[1,]'"], "integer[]": ["'{1,2'", "'[0:1]={5,6}'", "'{a}'"],
        "bytea": ["'abc'", "'\\xZZ'", "'a\\\\b'"],
    }.items():
        out.append(f"\n# text in quotes to {target}")
        out += [f"SELECT {t}::{target}" for t in texts]
    return out


def table(columns):
    """Rows for aggregates: all values of each type, NULLs and duplicates."""
    pools = [[v for v in POOLS[t] if "nfinity" not in v and "NaN" not in v and "1e3" not in v and "922" not in v and "214748" not in v and "3276" not in v] for t in columns]
    rows = []
    for n in range(7):
        row = ["NULL" if n == 3 + i else p[n % len(p)] for i, p in enumerate(pools)]
        rows.append(f"({n}, {n % 2}, " + ", ".join(f"{literal(v, t)}" if v != "NULL" else f"NULL::{t}" for v, t in zip(row, columns)) + ")")
    return f"(VALUES {', '.join(rows)}) v(i, g, " + ", ".join("xyz"[: len(columns)]) + ")"


def aggregates(lines):
    out = []
    ordered = {"percentile_cont", "percentile_disc", "mode"}
    for name, kind, _, _, _, _, args, ret in sorted(l for l in lines if l[1] == "a"):
        types = args.split(",") if args else []
        if SKIP.search(name) or name in ("rank", "dense_rank", "percent_rank", "cume_dist"):
            continue
        out.append(f"\n# {name}({args})")
        for chosen in concrete(types):
            if any(t not in POOLS for t in chosen):
                continue
            if name in ordered:
                fraction = chosen[0] == "double precision" and len(chosen) == 2
                call = lambda d="": f"{name}({'0.3' if fraction else ''}) WITHIN GROUP (ORDER BY x)"
                rows = table(chosen[-1:])
                out += [f"SELECT {call()} FROM {rows}", f"SELECT g, {call()} FROM {rows} GROUP BY g ORDER BY g", f"SELECT {call()} FROM {rows} WHERE i > 90"]
                continue
            names = "*" if not chosen else ", ".join("xyz"[: len(chosen)])
            rows = table(chosen or ["integer"])
            # The order matters for some, so it is always given.
            order = " ORDER BY i" if chosen else ""
            out += [
                f"SELECT {name}({names}{order}) FROM {rows}",
                f"SELECT {name}({names}{order}) FROM {rows} WHERE i > 90",
                f"SELECT {name}({names}{order}) FROM {rows} WHERE i = 3",
                f"SELECT {name}({names}{order}) FILTER (WHERE i < 3) FROM {rows}",
                f"SELECT g, {name}({names}{order}) FROM {rows} GROUP BY g ORDER BY g",
                f"SELECT i, {name}({names}) OVER (ORDER BY i ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM {rows} ORDER BY i",
            ]
            if len(chosen) == 1:
                out.append(f"SELECT {name}(DISTINCT x ORDER BY x) FROM {rows}")
    return out


def windows():
    rows = "(VALUES (1,'a',10),(2,'a',20),(3,'a',20),(4,'b',NULL),(5,'b',5),(6,'b',5),(7,NULL,1)) v(i,g,x)"
    calls = ["row_number()", "rank()", "dense_rank()", "percent_rank()", "cume_dist()", "ntile(2)", "ntile(9)", "ntile(0)", "ntile(NULL)", "lag(x)", "lag(x, 2)", "lag(x, 1, -1)",
             "lag(x, NULL)", "lag(x, -1)", "lead(x)", "lead(x, 2)", "lead(x, 1, -1)", "lead(x, 0)", "first_value(x)", "last_value(x)", "nth_value(x, 2)", "nth_value(x, 0)",
             "nth_value(x, 9)", "nth_value(x, NULL)", "sum(x)", "count(*)", "count(x)", "avg(x)", "min(x)", "max(x)", "array_agg(x)", "string_agg(g, ',')"]
    overs = ["ORDER BY x, i", "ORDER BY x DESC", "PARTITION BY g ORDER BY i", "PARTITION BY g ORDER BY x", "ORDER BY i ROWS BETWEEN 2 PRECEDING AND CURRENT ROW",
             "ORDER BY x RANGE BETWEEN 5 PRECEDING AND 5 FOLLOWING", "ORDER BY x GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING EXCLUDE CURRENT ROW",
             "ORDER BY i ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE TIES", ""]
    out = []
    for call in calls:
        out.append(f"\n# {call}")
        for over in overs:
            if not over and not call.startswith(("count", "sum", "avg", "min", "max")):
                continue
            # Rows that are equal for the window have no fixed order.
            if over == "ORDER BY x DESC" and call.startswith(("row", "ntile", "l", "first", "nth", "array", "string")):
                over = "ORDER BY x DESC, i DESC"
            if over == "PARTITION BY g ORDER BY x" and call.startswith(("row", "ntile", "l", "first", "nth", "array", "string")):
                over = "PARTITION BY g ORDER BY x, i DESC"
            if "RANGE" in over or "GROUPS" in over:
                if call.startswith(("array", "string", "first", "last", "nth", "l", "row", "ntile")):
                    continue
            out.append(f"SELECT i, {call} OVER ({over}) FROM {rows} ORDER BY i")
    return out


def write(name, lines, setup=()):
    head = ["# Made by tools/sql_tests/generate.py; PostgreSQL 18 gives the expected results"]
    head += [f"setup {s}" for s in setup]
    text = "\n".join(head + lines) + "\n"
    (OUT / f"calls_{name}.txt").write_text(text, encoding="utf8", newline="\n")
    print(name, sum(1 for l in lines if l and not l.startswith(("#", "\n#"))))


signatures = [l.split("|") for l in (HERE / "signatures.txt").read_text(encoding="utf8").splitlines()]
# `||` is written with the separator itself.
split = {"F": 8, "O": 4}
by_kind = {"F": [], "O": []}
for line in (HERE / "signatures.txt").read_text(encoding="utf8").splitlines():
    kind, rest = line[0], line[2:]
    if kind == "O":
        operator, left, right, ret = re.fullmatch(r"(.+?)\|([\w \[\]\"]*)\|([\w \[\]\"]*)\|([\w \[\]\"]*)", rest).groups()
        by_kind["O"].append((operator, left, right, ret))
    elif kind == "F":
        by_kind["F"].append(tuple(rest.split("|")))
write("functions", functions(by_kind["F"]), ["CREATE TABLE x(a int, b text)"])
write("operators", operators(by_kind["O"]))
write("casts", casts())
write("aggregates", aggregates(by_kind["F"]))
write("windows", windows())
