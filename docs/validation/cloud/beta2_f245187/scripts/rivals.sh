#!/bin/bash
# Readers next to writers: DovetailDB, SQLite (embedded) and DovetailDB server, PostgreSQL 18 (pgbench).
V=/opt/dovetail-bench/val_f245187; R=$V/rivals; mkdir -p $R; cd $V; export PATH="/usr/lib/postgresql/18/bin:$PATH" PGPASSWORD=dt_secret
say(){ echo "$(date +%T) $*" >> $R/progress.txt; }
gcc -O2 -o mixed_sqlite mixed_sqlite.c /usr/lib/x86_64-linux-gnu/libsqlite3.so.0 -lpthread > $R/gcc.txt 2>&1; say "gcc rc $?"
new/target/release/dovetail-pgwire --help > $R/server_help.txt 2>&1
[ "$1" = check ] && { ./mixed_sqlite $V/sqx prep > $R/check.txt 2>&1; cat $R/check.txt $R/gcc.txt $R/server_help.txt; rm -f $R/progress.txt; exit; }
while systemctl is-active -q dtcmp2 || systemctl is-active -q dtbis; do sleep 5; done
for i in 1 2 3 4 5; do p_new/target/release/mixed $V/sqx >> $R/dovetail.txt 2>&1; ./mixed_sqlite $V/sqx text >> $R/sqlite_text.txt 2>&1; ./mixed_sqlite $V/sqx prep >> $R/sqlite_prep.txt 2>&1; done; say "embedded rc $?"
echo 'CREATE TABLE mx (id BIGINT PRIMARY KEY, g BIGINT, n BIGINT);' > s.sql; seq 0 19999 | awk 'NR%500==1{if(NR>1)print ";";printf "INSERT INTO mx VALUES "}{printf "%s(%d,%d,0)",(NR%500==1?"":","),$1,$1%2000}END{print ";"}' >> s.sql; echo 'CREATE INDEX mxg ON mx (g);' >> s.sql
printf '\\set g random(0, 1999)\nSELECT id FROM mx WHERE g = :g;\n' > r.pgb; for w in 0 1; do printf "\\\\set id random(0, 9999) * 2 + $w\n\\\\set n random(0, 1000000)\nUPDATE mx SET n = :n WHERE id = :id;\n" > w$w.pgb; done
rm -rf srv; mkdir srv; new/target/release/dovetail-pgwire $V/srv/a.dtdb --port 15999 --user postgres --password dt_secret > $R/server.txt 2>&1 & S=$!; sleep 2
C="-h 127.0.0.1 -U postgres"; for t in "15432 pg18" "15999 dovetail"; do set -- $t; psql $C -p $1 -d dovetail -c 'DROP TABLE IF EXISTS mx' -f s.sql > $R/setup_$2.txt 2>&1; say "setup $2 rc $?"; done
psql $C -p 15432 -d dovetail -c 'VACUUM ANALYZE mx' >> $R/setup_pg18.txt 2>&1
B(){ pgbench -n $C -p $1 -T 6 "${@:3}" dovetail 2>&1 | awk -v k=$2 '/^tps/{print k,$3} /failed trans/{print "#",k,$0} /error|ERROR/{print "#",k,$0}'; }
for i in 1 2 3 4 5; do for t in "15432 pg18" "15999 dovetail"; do set -- $t; O=$R/wire_$2.txt
 B $1 index_2r_0w_reads -c2 -j1 -f r.pgb >> $O; B $1 index_2r_2w_writes0 -c1 -f w0.pgb >> $O & a=$!; B $1 index_2r_2w_writes1 -c1 -f w1.pgb >> $O & b=$!; B $1 index_2r_2w_reads -c2 -j1 -f r.pgb >> $O; wait $a $b; done; done; say "wire rc $?"
kill $S
# The trial run of this test overlapped with one round of the comparison: measure that again.
for x in new old; do $x/target/release/examples/pg18_and_scaling_bench --mode pg18-4v --server-bin $V/$x/target/release/dovetail-pgwire --pg-addr 127.0.0.1:15432 --pg-user postgres --pg-pass dt_secret --pg-db dovetail --out-json $V/cmp/pg_${x}_4.json > $V/cmp/pg_${x}_4.txt 2>&1; say "pg $x round 4 rc $?"; done
psql $C -p 15432 -d dovetail -c 'DROP TABLE mx' > /dev/null; say DONE