#!/bin/bash
# DovetailDB (new, beta 2), SQLite and PostgreSQL 18 on one machine, one after the other
F=$1; R=$F/res; mkdir -p $R $F/d; cd $F; B2=/opt/dovetail-bench/val_f245187/new; export PGPASSWORD=PASSWORD
export HOME=/root RUSTUP_HOME=/root/.rustup CARGO_HOME=/root/.cargo PATH="/root/.cargo/bin:/usr/lib/postgresql/18/bin:/usr/local/bin:/usr/bin:/bin" CARGO_TERM_COLOR=never TMPDIR=$F/d
say(){ echo "$(date +%T) $*" >> $R/progress.txt; }
systemctl stop postgresql@18-main; say start
cp /opt/dovetail-bench/cross_platform/pg18_and_scaling_bench.rs src/crates/dovetail-pgwire/examples/
(cd src && cargo build --release -p dovetail-pgwire --bin dovetail-pgwire --example pg18_and_scaling_bench --example pgwire_bench && cargo build --release -p dovetail-db --example bench_harness --example compare_sqlite && cargo build --release -p dovetail-ffi) > $R/build.txt 2>&1; say "build rc $?"
N=$F/src/target/release; T=$B2/target/release; ls $T/dovetail-pgwire $T/examples/bench_harness $T/examples/pg18_and_scaling_bench > $R/b2_binaries.txt 2>&1
python3 - > $F/b2.sql <<'P'
print("CREATE TABLE cu(id bigint PRIMARY KEY, name text, city text);CREATE TABLE o(id bigint PRIMARY KEY, cu bigint, amount bigint, note text);CREATE TABLE li(id bigint PRIMARY KEY, o bigint, qty bigint, price double precision, tag text);CREATE TABLE w(id bigint PRIMARY KEY, v bigint, t text);")
def put(t,n,f):
    for a in range(1,n+1,1000): print("INSERT INTO "+t+" VALUES "+",".join(f(g) for g in range(a,min(a+1000,n+1)))+";")
put("cu",10000,lambda g:f"({g},'cust{g}','city{g%50}')")
put("o",100000,lambda g:f"({g},{g%10000+1},{g*7%1000},'note {g}')")
put("li",1000000,lambda g:f"({g},{g%100000+1},{g%17},{(g%1000)*0.5},'tag{g%100}')")
put("w",100000,lambda g:f"({g},0,'some text {g}')")
print("CREATE INDEX o_cu ON o(cu);")
P
for i in 1 2 3; do for v in new b2; do x=$N/examples/compare_sqlite; [ $v = b2 ] && x=/opt/dovetail-bench/agents/main/target_b2/release/examples/compare_sqlite
 d=$(mktemp -d $F/d/cmp.XXXX); $x $d 1000000 > $R/emb_${v}_$i.txt 2>&1; say "embedded $v $i rc $?"; done; done
(cd $F/src && DOVETAIL_FFI_LIB=$N/libdovetail_ffi.so $N/examples/bench_harness --suite all --rounds 3 --md $R/harness_new.md --json $R/harness_new.json > $R/harness_new.txt 2>&1); say "harness new rc $?"
(cd $B2 && DOVETAIL_FFI_LIB=$T/libdovetail_ffi.so $T/examples/bench_harness --suite all --rounds 3 --md $R/harness_b2.md --json $R/harness_b2.json > $R/harness_b2.txt 2>&1); say "harness b2 rc $?"
# largest sum of what the processes of a server take (PSS), every 2 s
ram(){ local m=0 s; while [ -e $F/ram_on ]; do s=0; for p in $(pgrep -f "$1"); do s=$((s+$(awk '/^Pss:/{print $2}' /proc/$p/smaps_rollup 2>/dev/null || echo 0)+0)); done; [ $s -gt $m ] && { m=$s; echo $((m/1024)) > $2; }; sleep 2; done; }
speed(){ # name binary round
 if [ $1 = pg ]; then systemctl start postgresql@18-main; sleep 3; sudo -u postgres psql -p 15432 -qc "CREATE DATABASE cmp55_$3"; port=15432; db=cmp55_$3; pat='^postgres:|bin/postgres'; pid=
 else d=$(mktemp -d $F/d/srv.XXXX); $2 $d/x.dtdb --port 15999 --user postgres --password PASSWORD > $R/srv_$1_$3.txt 2>&1 & 
  sleep 2; pid=$(pgrep -f "$d/x.dtdb"); port=15999; db=postgres; pat="$d/x.dtdb"; fi
 touch $F/ram_on; ram "$pat" $R/ram_$1_$3.txt & r=$!
 LOAD=$([ $1 = b2 ] && echo $F/b2.sql) bash src/crates/dovetail-pgwire/tests/tmp_speed.sh $1 $port postgres $db $pid > $R/wire_$1_$3.txt 2>&1
 rm $F/ram_on; wait $r; psql -h 127.0.0.1 -p $port -U postgres -d $db -qc CHECKPOINT >> $R/wire_$1_$3.txt 2>&1
 if [ $1 = pg ]; then echo "pg disk_mb $(psql -h 127.0.0.1 -p $port -U postgres -d $db -Atc "SELECT round(sum(pg_total_relation_size(oid))/1048576.0,1) FROM pg_class WHERE relname IN ('cu','o','li','w')")" >> $R/wire_$1_$3.txt; systemctl stop postgresql@18-main
 else echo "$1 disk_mb $(($(stat -c %s $d/x.dtdb)/1048576)) log_mb $(($(stat -c %s $d/x.dtdb.dtwal)/1048576))" >> $R/wire_$1_$3.txt; kill $pid; while kill -0 $pid 2>/dev/null; do sleep 0.2; done; fi
 say "wire $1 $3"; }
for i in 1 2 3; do case $i in 2) o="pg b2 new";; *) o="new b2 pg";; esac; for v in $o; do [ $v = b2 ] && x=$T/dovetail-pgwire || x=$N/dovetail-pgwire; speed $v $x $i; done; done
systemctl start postgresql@18-main; sleep 3
psql -h 127.0.0.1 -p 15432 -U postgres -Atc "SELECT version()" -c "SELECT name||'='||setting||coalesce(unit,'') FROM pg_settings WHERE name IN ('shared_buffers','work_mem','fsync','synchronous_commit','wal_sync_method','max_parallel_workers_per_gather','jit','max_wal_size')" > $R/pg_settings.txt 2>&1
for i in 1 2 3; do o="new b2"; [ $i = 2 ] && o="b2 new"; for v in $o; do [ $v = b2 ] && x=$T || x=$N
 $N/examples/pg18_and_scaling_bench --mode pg18-4v --server-bin $x/dovetail-pgwire --pg-addr 127.0.0.1:15432 --pg-user postgres --pg-pass PASSWORD --pg-db dovetail --out-json $R/scen_${v}_$i.json > $R/scen_${v}_$i.txt 2>&1; say "scenarios $v $i rc $?"; done; done
systemctl stop postgresql@18-main; mkdir -p reh; cd reh
$N/examples/pgwire_bench --profile soak --scenario 60 --soak-secs 600 --server-bin $N/dovetail-pgwire --telemetry-dir $R/tel --out-json $R/reh.json --out-md $R/reh.md > $R/reh.txt 2>&1; say "rehearsal rc $?"
say DONE
