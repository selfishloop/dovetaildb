#!/bin/bash
# speed.sh <name> <port> <user> <db> <pid>: the same work for each server
n=$1; export PGHOST=127.0.0.1 PGPORT=$2 PGUSER=$3 PGDATABASE=$4 PGCONNECT_TIMEOUT=5; pid=$5
B=$(ls -d /usr/lib/postgresql/18/bin); q="$B/psql -X -q -At -v ON_ERROR_STOP=1"; W=/tmp/speed; mkdir -p $W
$q -c "DROP TABLE IF EXISTS li; DROP TABLE IF EXISTS o; DROP TABLE IF EXISTS cu; DROP TABLE IF EXISTS w" >/dev/null 2>&1
t0=$(date +%s%N)
if [ -n "$LOAD" ]; then $q -f $LOAD >/dev/null || { echo "$n setup FAILED"; exit 1; }; else $q <<'S' || { echo "$n setup FAILED"; exit 1; }
CREATE TABLE cu(id bigint PRIMARY KEY, name text, city text);
CREATE TABLE o(id bigint PRIMARY KEY, cu bigint, amount bigint, note text);
CREATE TABLE li(id bigint PRIMARY KEY, o bigint, qty bigint, price double precision, tag text);
CREATE TABLE w(id bigint PRIMARY KEY, v bigint, t text);
INSERT INTO cu SELECT g, 'cust' || g, 'city' || g % 50 FROM generate_series(1, 10000) g;
INSERT INTO o SELECT g, g % 10000 + 1, g * 7 % 1000, 'note ' || g FROM generate_series(1, 100000) g;
INSERT INTO li SELECT g, g % 100000 + 1, g % 17, (g % 1000) * 0.5, 'tag' || g % 100 FROM generate_series(1, 1000000) g;
INSERT INTO w SELECT g, 0, 'some text ' || g FROM generate_series(1, 100000) g;
CREATE INDEX o_cu ON o(cu);
S
fi
echo "$n load_ms $((($(date +%s%N)-t0)/1000000))"
$q -c "ANALYZE" >/dev/null 2>&1
heavy() { local k=$1; shift; local f=$W/$n.$k; : > $f.t
 for i in 1 2 3 4 5; do printf '\\timing on\n%s;\n' "$*" | timeout 60 $q > $f.o 2>$f.e || { echo "$n $k ERROR $(head -c 150 $f.e)"; return; }; grep '^Time' $f.o | sed 's/Time: \([0-9.]*\).*/\1/' >> $f.t; done
 echo "$n $k $(sort -n $f.t | sed -n 3p) $(grep -v '^Time' $f.o | md5sum | cut -c1-8)"; }
heavy count_sum "SELECT count(*), sum(qty) FROM li"
heavy filter "SELECT count(*) FROM li WHERE qty = 3 AND price > 100"
heavy group "SELECT tag, count(*), sum(qty) FROM li GROUP BY tag ORDER BY tag"
heavy group_many "SELECT count(*) FROM (SELECT o, sum(qty) FROM li GROUP BY o) s"
heavy topk "SELECT id, price FROM li ORDER BY price DESC, id LIMIT 10"
heavy order_pk_limit "SELECT id, tag FROM li ORDER BY id LIMIT 10"
heavy order_pk_desc "SELECT id, tag FROM li ORDER BY id DESC LIMIT 10"
heavy join2 "SELECT count(*), sum(li.qty) FROM li JOIN o ON li.o = o.id WHERE o.amount < 100"
heavy join3 "SELECT cu.city, sum(li.qty) FROM li JOIN o ON li.o = o.id JOIN cu ON o.cu = cu.id GROUP BY cu.city ORDER BY cu.city"
heavy distinct "SELECT count(DISTINCT o) FROM li"
heavy window "SELECT max(r) FROM (SELECT row_number() OVER (PARTITION BY cu ORDER BY amount, id) r FROM o) s"
heavy like "SELECT count(*) FROM li WHERE tag LIKE '%g7%'"
heavy exists "SELECT count(*) FROM cu WHERE EXISTS (SELECT 1 FROM o WHERE o.cu = cu.id AND o.amount > 990)"
heavy read_all "SELECT id, qty, tag FROM li WHERE id <= 200000 ORDER BY id"
echo 'SELECT 1;' > $W/one.sql
echo '\set k random(1, 100000)
SELECT id, cu, amount, note FROM o WHERE id = :k;' > $W/pk.sql
echo '\set k random(1, 99000)
SELECT id, amount FROM o WHERE id BETWEEN :k AND :k + 100 ORDER BY id;' > $W/range.sql
echo '\set k random(1, 100000)
UPDATE w SET v = v + 1 WHERE id = :k;' > $W/upd.sql
echo '\set k random(1, 100000)
BEGIN;
SELECT v FROM w WHERE id = :k;
UPDATE w SET v = v + 1 WHERE id = :k;
COMMIT;' > $W/tx.sql
for s in one pk range upd tx; do for c in 1 32; do
 r=$($B/pgbench -n -M prepared -f $W/$s.sql -c $c -j $([ $c = 1 ] && echo 1 || echo 4) -T 5 2>&1); echo "$n ${s}_c$c $(echo "$r" | sed -n 's/^tps = \([0-9]*\).*/\1/p') $(echo "$r" | grep -i 'error\|failed' | grep -v 'failed transactions: 0' | head -1 | cut -c1-120)"
done; done
echo "$n sum_w $($q -c 'SELECT count(*), sum(v) > 0 FROM w')"
if [ -n "$pid" ]; then echo "$n rss_mb $(awk '/VmRSS/{print int($2/1024)}' /proc/$pid/status) peak_mb $(awk '/VmHWM/{print int($2/1024)}' /proc/$pid/status)"; fi
