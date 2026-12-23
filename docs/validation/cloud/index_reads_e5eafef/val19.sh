#!/bin/bash
# Short validation of HEAD and speed next to 1847f1b and SQLite. Nothing runs in parallel.
B=/opt/dovetail-bench; O=$B/val_1847f1b; F=$B/val_f245187; V=$B/val_index; R=$V/res; mkdir -p $R $V/new; cd $V
export HOME=/root RUSTUP_HOME=/root/.rustup CARGO_HOME=/root/.cargo PATH="/root/.cargo/bin:/usr/local/bin:/usr/bin:/bin:$PATH" CARGO_TERM_COLOR=never
say(){ echo "$(date +%T) $*" >> $R/progress.txt; }
say "start $(nproc) cpus $(rustc --version)"
tar xzf src.tgz -C new; cp $F/hardening_suite.rs new/crates/dovetail-pgwire/examples/; [ -f $O/new/Cargo.lock ] && cp $O/new/Cargo.lock new/
gcc -O2 -o sq_id $F/mixed_sqlite.c /usr/lib/x86_64-linux-gnu/libsqlite3.so.0 -lpthread > $R/gcc.txt 2>&1; gcc -O2 -o sq_n mixed_sqlite_n.c /usr/lib/x86_64-linux-gnu/libsqlite3.so.0 -lpthread >> $R/gcc.txt 2>&1; say "gcc rc $?"
for x in new old; do d=$V/new; [ $x = old ] && d=$O/new; mkdir -p p_$x/src/bin; tar -C p_$x -xf $F/probes.tar Cargo.toml; sed -i "s#D:/Vibeprojects/dovetaildb#$d#" p_$x/Cargo.toml; cp mixed2.rs p_$x/src/bin/; (cd p_$x && cargo build --release --bins > $R/build_$x.txt 2>&1); say "bench build $x rc $?"; done
for i in 1 2 3 4 5; do for c in id n; do for m in text prep; do for x in old new; do p_$x/target/release/mixed2 $V/sp $c $m >> $R/${x}_${c}_$m.txt 2>&1; done; ./sq_$c $V/sqx $m >> $R/sqlite_${c}_$m.txt 2>&1; done; done; done; say "speed rc $?"
(cd new && cargo test --release --workspace --no-fail-fast > $R/workspace.txt 2>&1); say "workspace rc $?"
(cd new && INDEX_TEST_SECONDS=60 cargo test --release -p dovetail-db --test index_select -- --nocapture > $R/index_60s.txt 2>&1); say "index 60s rc $?"
(cd new && cargo test --release -p dovetail-db -p dovetail-storage -p dovetail-wal --features dovetail-db/failpoints --no-fail-fast > $R/failpoint_tests.txt 2>&1); say "failpoint tests rc $?"
(cd new && cargo build --release -p dovetail-pgwire --example hardening_suite && CARGO_TARGET_DIR=$V/tfp cargo build --release -p dovetail-pgwire --example hardening_suite --features dovetail-db/failpoints) > $R/build_suite.txt 2>&1; say "suite build rc $?"
mkdir -p r1 r2; H=$V/new/target/release/examples/hardening_suite
(cd r1; $H --mode durability --out-json $R/durability.json > $R/durability.txt 2>&1); say "durability rc $?"
(cd r2; $H --mode crash --failpoint-bin $V/tfp/release/examples/hardening_suite --out-json $R/crash.json > $R/crash.txt 2>&1); say "crash rc $?"
say DONE
