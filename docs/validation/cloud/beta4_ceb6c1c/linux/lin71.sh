#!/bin/bash
# DovetailDB (beta 4, beta 3), SQLite and PostgreSQL 18 on one machine, one after the other
F=$1; R=$F/res; mkdir -p $R $F/d; cd $F; B2=$F/b3; export PGPASSWORD=PASSWORD
export HOME=/root RUSTUP_HOME=/root/.rustup CARGO_HOME=/root/.cargo PATH="/root/.cargo/bin:/usr/lib/postgresql/18/bin:/usr/local/bin:/usr/bin:/bin" CARGO_TERM_COLOR=never TMPDIR=$F/d
say(){ echo "$(date +%T) $*" >> $R/progress.txt; }
systemctl stop postgresql@18-main; say start
cp /opt/dovetail-bench/cross_platform/pg18_and_scaling_bench.rs src/crates/dovetail-pgwire/examples/; cp $F/tmp_speed.sh src/crates/dovetail-pgwire/tests/
(cd src && cargo build --release -p dovetail-pgwire --bin dovetail-pgwire --example pg18_and_scaling_bench --example pgwire_bench && cargo build --release -p dovetail-db --example bench_harness --example compare_sqlite && cargo build --release -p dovetail-ffi) > $R/build.txt 2>&1; say "build rc $?"
(cd b3 && cargo build --release -p dovetail-pgwire --bin dovetail-pgwire && cargo build --release -p dovetail-db --example bench_harness --example compare_sqlite && cargo build --release -p dovetail-ffi) > $R/build3.txt 2>&1; say "build beta 3 rc $?"
N=$F/src/target/release; T=$B2/target/release; ls $T/dovetail-pgwire $T/examples/bench_harness $T/examples/compare_sqlite > $R/b3_binaries.txt 2>&1
for i in 1 2 3; do for v in new b3; do x=$N/examples/compare_sqlite; [ $v = b3 ] && x=$T/examples/compare_sqlite
 d=$(mktemp -d $F/d/cmp.XXXX); $x $d 1000000 > $R/emb_${v}_$i.txt 2>&1; say "embedded $v $i rc $?"; done; done
(cd $F/src && DOVETAIL_FFI_LIB=$N/libdovetail_ffi.so $N/examples/bench_harness --suite all --rounds 3 --md $R/harness_new.md --json $R/harness_new.json > $R/harness_new.txt 2>&1); say "harness new rc $?"
(cd $B2 && DOVETAIL_FFI_LIB=$T/libdovetail_ffi.so $T/examples/bench_harness --suite all --rounds 3 --md $R/harness_b3.md --json $R/harness_b3.json > $R/harness_b3.txt 2>&1); say "harness b3 rc $?"
# largest sum of what the processes of a server take (PSS), every 2 s
ram(){ local m=0 s; while [ -e $F/ram_on ]; do s=0; for p in $(pgrep -f "$1"); do s=$((s+$(awk '/^Pss:/{print $2}' /proc/$p/smaps_rollup 2>/dev/null || echo 0)+0)); done; [ $s -gt $m ] && { m=$s; echo $((m/1024)) > $2; }; sleep 2; done; }
speed(){ # name binary round
 if [ $1 = pg ]; then systemctl start postgresql@18-main; sleep 3; sudo -u postgres psql -p 15432 -qc "CREATE DATABASE cmp75_$3"; port=15432; db=cmp75_$3; pat='^postgres:|bin/postgres'; pid=
 else d=$(mktemp -d $F/d/srv.XXXX); J=; [ $1 = jem ] && J=/usr/lib/x86_64-linux-gnu/libjemalloc.so.2; env ${J:+LD_PRELOAD=$J} $2 $d/x.dtdb --port 15999 --user postgres --password PASSWORD > $R/srv_$1_$3.txt 2>&1 & 
  sleep 2; pid=$(pgrep -f "$d/x.dtdb"); port=15999; db=postgres; pat="$d/x.dtdb"; fi
 touch $F/ram_on; ram "$pat" $R/ram_$1_$3.txt & r=$!
 bash src/crates/dovetail-pgwire/tests/tmp_speed.sh $1 $port postgres $db $pid > $R/wire_$1_$3.txt 2>&1
 cat $R/ram_$1_$3.txt | sed "s/^/$1 ram_old_kinds_mb /" | tail -1 >> $R/wire_$1_$3.txt
 psql -h 127.0.0.1 -p $port -U postgres -d $db -qc CHECKPOINT >> $R/wire_$1_$3.txt 2>&1
 if [ $1 = pg ]; then echo "pg disk_mb $(psql -h 127.0.0.1 -p $port -U postgres -d $db -Atc "SELECT round(sum(pg_total_relation_size(oid))/1048576.0,1) FROM pg_class WHERE relname IN ('cu','o','li','w')")" >> $R/wire_$1_$3.txt
 else echo "$1 disk_mb $(($(stat -c %s $d/x.dtdb)/1048576)) log_mb $(($(stat -c %s $d/x.dtdb.dtwal)/1048576))" >> $R/wire_$1_$3.txt; fi
 [ $1 = b3 ] || { bash $F/kinds.sh $1 $port postgres $db > $R/kinds_$1_$3.txt 2>&1; say "kinds $1 $3"; }
 if [ $1 != pg ]; then sleep 15; echo "$1 $(grep -c jemalloc /proc/$pid/maps) jemalloc_maps" >> $R/alloc.txt; echo "$1 idle_after_mb $(awk '/^Pss:/{print int($2/1024)}' /proc/$pid/smaps_rollup)" >> $R/wire_$1_$3.txt; fi
 rm $F/ram_on; wait $r
 if [ $1 = pg ]; then systemctl stop postgresql@18-main; else kill $pid; while kill -0 $pid 2>/dev/null; do sleep 0.2; done; fi
 say "wire $1 $3"; }
for i in 1 2 3; do case $i in 1) o="new b3 pg";; 2) o="pg b3 new";; *) o="new pg b3";; esac; for v in $o; do [ $v = b3 ] && x=$T/dovetail-pgwire || x=$N/dovetail-pgwire; speed $v $x $i; done; done
systemctl start postgresql@18-main; sleep 3
psql -h 127.0.0.1 -p 15432 -U postgres -Atc "SELECT version()" -c "SELECT name||'='||setting||coalesce(unit,'') FROM pg_settings WHERE name IN ('shared_buffers','work_mem','fsync','synchronous_commit','wal_sync_method','max_parallel_workers_per_gather','jit','max_wal_size')" > $R/pg_settings.txt 2>&1
for i in 1 2 3; do o="new b3"; [ $i = 2 ] && o="b3 new"; for v in $o; do [ $v = b3 ] && x=$T || x=$N
 $N/examples/pg18_and_scaling_bench --mode pg18-4v --server-bin $x/dovetail-pgwire --pg-addr 127.0.0.1:15432 --pg-user postgres --pg-pass PASSWORD --pg-db dovetail --out-json $R/scen_${v}_$i.json > $R/scen_${v}_$i.txt 2>&1; say "scenarios $v $i rc $?"; done; done
systemctl stop postgresql@18-main
say DONE
