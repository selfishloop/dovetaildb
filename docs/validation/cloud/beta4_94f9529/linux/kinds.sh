#!/bin/bash
# kinds.sh <name> <port> <user> <db>: the query kinds that are new in beta 4; same work for each server
n=$1; export PGHOST=127.0.0.1 PGPORT=$2 PGUSER=$3 PGDATABASE=$4 PGCONNECT_TIMEOUT=5
B=/usr/lib/postgresql/18/bin; q="$B/psql -X -q -At -v ON_ERROR_STOP=1"; W=$(mktemp -d)
one() { # name, statements once: time of the last one
 local k=$1; shift; printf '\\timing on\n%s;\n' "$*" | timeout 300 $q > $W/o 2>$W/e || { echo "$n $k ERROR $(head -c 200 $W/e | tr '\n' ' ')"; return; }
 echo "$n $k $(grep '^Time' $W/o | tail -1 | sed 's/Time: \([0-9.]*\).*/\1/') $(grep -v '^Time' $W/o | md5sum | cut -c1-8)"; }
five() { local k=$1; shift; : > $W/t
 for i in 1 2 3 4 5; do printf '\\timing on\n%s;\n' "$*" | timeout 120 $q > $W/o 2>$W/e || { echo "$n $k ERROR $(head -c 200 $W/e | tr '\n' ' ')"; return; }; grep '^Time' $W/o | tail -1 | sed 's/Time: \([0-9.]*\).*/\1/' >> $W/t; done
 echo "$n $k $(sort -n $W/t | sed -n 3p) $(grep -v '^Time' $W/o | md5sum | cut -c1-8)"; }
rate() { # name clients script
 local r=$($B/pgbench -n -M prepared -f $3 -c $2 -j $([ $2 = 1 ] && echo 1 || echo 4) -T 5 2>&1); echo "$n $1_c$2 $(echo "$r" | sed -n 's/^tps = \([0-9]*\).*/\1/p') $(echo "$r" | grep -i 'error\|aborted' | head -1 | cut -c1-160)"; }
$q <<'S' || echo "$n kinds setup FAILED"
CREATE TABLE b(id bigint PRIMARY KEY, v bigint, t text);
INSERT INTO b SELECT g, g % 1000, 'some text ' || g FROM generate_series(1, 200000) g;
CREATE VIEW bv AS SELECT id, v, t FROM b WHERE v < 1000000000 WITH CHECK OPTION;
CREATE TABLE d(id bigint PRIMARY KEY, j jsonb, s text);
INSERT INTO d SELECT g, jsonb_build_object('id', g, 'city', 'c' || g % 50, 'items', jsonb_build_array(jsonb_build_object('sku', g % 97, 'qty', g % 7), jsonb_build_object('sku', g % 89, 'qty', g % 5), jsonb_build_object('sku', g % 83, 'qty', 1))), '{"a":' || g || ',"b":[1,2,3]}' FROM generate_series(1, 100000) g;
CREATE TABLE src(id bigint PRIMARY KEY, t text);
INSERT INTO src SELECT g, (SELECT string_agg(md5((g * 100 + x)::text), '' ORDER BY x) FROM generate_series(1, 30) x) FROM generate_series(1, 50000) g;
S
$q -c ANALYZE >/dev/null 2>&1
# writing through a view against writing to the table
echo '\set k random(1, 200000)
UPDATE b SET v = (v + 1) % 1000 WHERE id = :k;' > $W/ut.sql; sed 's/UPDATE b /UPDATE bv /' $W/ut.sql > $W/uv.sql
for c in 1 32; do rate table_update $c $W/ut.sql; rate view_update $c $W/uv.sql; done
one table_insert_100k "INSERT INTO b SELECT g, 1, 'x' FROM generate_series(1000001, 1100000) g"
one view_insert_100k "INSERT INTO bv SELECT g, 1, 'x' FROM generate_series(2000001, 2100000) g"
one table_update_100k "UPDATE b SET v = 2 WHERE id BETWEEN 1000001 AND 1100000"
one view_update_100k "UPDATE bv SET v = 2 WHERE id BETWEEN 2000001 AND 2100000"
one table_delete_100k "DELETE FROM b WHERE id BETWEEN 1000001 AND 1100000"
one view_delete_100k "DELETE FROM bv WHERE id BETWEEN 2000001 AND 2100000"
# materialized views
one matview_create "CREATE MATERIALIZED VIEW mv AS SELECT v, count(*) c, sum(id) s FROM b GROUP BY v"
one matview_create_200k "CREATE MATERIALIZED VIEW mb AS SELECT id, t || 'x' t FROM b"
$q -c "CREATE UNIQUE INDEX mb_id ON mb(id)" || echo "$n matview index FAILED"
five matview_refresh "REFRESH MATERIALIZED VIEW mv"; five matview_refresh_200k "REFRESH MATERIALIZED VIEW mb"
five matview_refresh_conc_200k "REFRESH MATERIALIZED VIEW CONCURRENTLY mb"
five matview_read "SELECT count(*), sum(length(t)) FROM mb"
# JSON
five json_arrow "SELECT count(*) FROM d WHERE j->>'city' = 'c7'"
five json_value "SELECT count(*) FROM d WHERE json_value(j, '\$.city') = 'c7'"
five json_value_int "SELECT sum(json_value(j, '\$.items[0].qty' RETURNING int)) FROM d"
five json_query "SELECT sum(length(json_query(j, '\$.items[1]')::text)) FROM d"
five json_exists "SELECT count(*) FROM d WHERE json_exists(j, '\$.items[*] ? (@.sku == 5)')"
five json_table "SELECT count(*), sum(x.qty) FROM d, json_table(j, '\$.items[*]' COLUMNS (sku int PATH '\$.sku', qty int PATH '\$.qty')) x WHERE x.sku < 50"
five jsonb_array_elements "SELECT count(*), sum((x->>'qty')::int) FROM d, jsonb_array_elements(j->'items') x WHERE (x->>'sku')::int < 50"
five is_json "SELECT count(*) FROM d WHERE s IS JSON OBJECT"
# LISTEN / NOTIFY
echo "NOTIFY ch, 'hello';" > $W/no.sql; echo '\set k random(1, 200000)
BEGIN;
UPDATE b SET v = (v + 1) % 1000 WHERE id = :k;
NOTIFY ch;
COMMIT;' > $W/nu.sql
for c in 1 32; do rate notify $c $W/no.sql; done
touch $W/on; (echo "LISTEN ch;"; while [ -e $W/on ]; do echo "SELECT 1;"; sleep 0.05; done; sleep 1; echo "SELECT 1;") | $q > $W/got 2>&1 & l=$!; sleep 0.5
for c in 1 32; do rate notify_listener $c $W/no.sql; rate update_notify_listener $c $W/nu.sql; done
rm $W/on; wait $l; echo "$n notify_received $(grep -c Asynchronous $W/got)"
# long texts in an index (960 characters; PostgreSQL's limit is about 2,700 bytes)
one long_text_load "CREATE TABLE lt(id bigint PRIMARY KEY, t text); INSERT INTO lt SELECT * FROM src"
one long_text_index "CREATE UNIQUE INDEX lt_t ON lt(t)"
one long_text_insert_10k "INSERT INTO lt SELECT id + 100000, 'n' || t FROM src WHERE id <= 10000"
echo '\set k random(1, 50000)
SELECT l.id FROM src s JOIN lt l ON l.t = s.t WHERE s.id = :k;' > $W/ltq.sql; for c in 1 32; do rate long_text_lookup $c $W/ltq.sql; done
one longer_text_index "CREATE TABLE l3 AS SELECT id, t || t || t || t t FROM src WHERE id <= 10000; CREATE UNIQUE INDEX l3_t ON l3(t)"
# REINDEX
$q -c "CREATE INDEX b_v ON b(v)" -c "CREATE INDEX b_t ON b(t)"
five create_index_200k "DROP INDEX IF EXISTS b_x; CREATE INDEX b_x ON b(t, v)"
five reindex_index_200k "REINDEX INDEX b_t"; five reindex_table_200k "REINDEX TABLE b"
# keys that are checked later
$q -c "CREATE TABLE kn(id bigint PRIMARY KEY, u bigint UNIQUE)" -c "CREATE TABLE ki(id bigint PRIMARY KEY DEFERRABLE, u bigint UNIQUE DEFERRABLE)" -c "CREATE TABLE kd(id bigint PRIMARY KEY DEFERRABLE INITIALLY DEFERRED, u bigint UNIQUE DEFERRABLE INITIALLY DEFERRED)"
for t in kn ki kd; do one ${t}_insert_100k "INSERT INTO $t SELECT g, g FROM generate_series(1, 100000) g"; one ${t}_update_100k "UPDATE $t SET u = u + 1000000"; done
one ki_shift_100k "UPDATE ki SET id = id + 1"; one kd_shift_100k "UPDATE kd SET id = id + 1"
$q -c "CREATE SEQUENCE sq START 10000000"; for t in kn ki kd; do echo "INSERT INTO $t SELECT x, x FROM (SELECT nextval('sq') x) s;" > $W/k.sql; for c in 1 32; do rate ${t}_insert $c $W/k.sql; done; done
# What an index answers alone or in its order, and foreign keys
$q -c "CREATE TABLE io(id bigint PRIMARY KEY, cu int NOT NULL, st int NOT NULL, day date NOT NULL, total bigint)" -c "INSERT INTO io SELECT g, g % 5000, g % 7, date '2025-01-01' + (g % 700)::int, g % 9973 FROM generate_series(1, 500000) g" -c "CREATE INDEX io_day ON io(day)" -c "CREATE INDEX io_st ON io(st, id)" -c "VACUUM ANALYZE io"
five index_newest_20 "SELECT id, total FROM io ORDER BY day DESC, id DESC LIMIT 20"
five index_state_newest_20 "SELECT id, total FROM io WHERE st = 3 ORDER BY id DESC LIMIT 20"
five index_offset_2000 "SELECT id FROM io WHERE st = 3 ORDER BY id DESC LIMIT 20 OFFSET 2000"
five index_only_count "SELECT st, count(*) FROM io GROUP BY st ORDER BY st"
five index_only_month "SELECT count(*) FROM io WHERE day >= '2025-03-01' AND day < '2025-04-01'"
$q -c "CREATE TABLE pa(id bigint PRIMARY KEY, v int)" -c "INSERT INTO pa SELECT g, 0 FROM generate_series(1, 100000) g" -c "CREATE TABLE ch(id bigint PRIMARY KEY, pa bigint REFERENCES pa ON DELETE CASCADE)" -c "CREATE INDEX ch_pa ON ch(pa)"
one foreign_key_insert_100k "INSERT INTO ch SELECT g, g % 100000 + 1 FROM generate_series(1, 100000) g"
one foreign_key_cascade_50k "DELETE FROM pa WHERE id % 2 = 0"
one check "SELECT (SELECT count(*) FROM b), (SELECT count(*) FROM lt), (SELECT count(*) FROM src)"
