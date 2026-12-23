#!/bin/bash
# Short validation of 1847f1b and speed next to f245187 and SQLite. Nothing runs in parallel.
O=/opt/dovetail-bench/val_f245187; V=/opt/dovetail-bench/val_1847f1b; R=$V/res; mkdir -p $R $V/new; cd $V
export HOME=/root RUSTUP_HOME=/root/.rustup CARGO_HOME=/root/.cargo PATH="/root/.cargo/bin:/usr/local/bin:/usr/bin:/bin:$PATH" CARGO_TERM_COLOR=never
say(){ echo "$(date +%T) $*" >> $R/progress.txt; }
say "start $(nproc) cpus $(rustc --version)"
tar xzf src.tgz -C new; cp $O/hardening_suite.rs new/crates/dovetail-pgwire/examples/; [ -f $O/new/Cargo.lock ] && cp $O/new/Cargo.lock new/
for x in new old; do d=$V/new; [ $x = old ] && d=$O/new; mkdir -p p_$x/src/bin; tar -C p_$x -xf $O/probes.tar Cargo.toml; echo "dovetail-txn={path=\"D:/Vibeprojects/dovetaildb/crates/dovetail-txn\"}" >> p_$x/Cargo.toml; sed -i "s#D:/Vibeprojects/dovetaildb#$d#" p_$x/Cargo.toml; cp $O/p_new/src/bin/mixed.rs wait.rs p_$x/src/bin/; cp main.rs p_$x/src/bin/uniq.rs; (cd p_$x && cargo build --release --bins > $R/build_$x.txt 2>&1); say "bench build $x rc $?"; done
rm -rf $V/sp; for i in 1 2 3 4 5; do for x in old new; do for b in mixed wait uniq; do p_$x/target/release/$b $V/sp >> $R/${b}_$x.txt 2>&1; done; done; $O/mixed_sqlite $V/sqx text >> $R/sqlite_text.txt 2>&1; $O/mixed_sqlite $V/sqx prep >> $R/sqlite_prep.txt 2>&1; done; say "speed rc $?"
(cd new && cargo test --release --workspace --no-fail-fast > $R/workspace.txt 2>&1); say "workspace rc $?"
(cd new && SCAN_TEST_SECONDS=60 cargo test --release -p dovetail-db --test scan_next_to_writers -- --nocapture > $R/scan_60s.txt 2>&1); say "scan 60s rc $?"
U=$(ls -t new/target/release/deps/unique_index_open_txn-* | grep -v '\.d$' | head -1); n=0; for i in $(seq 40); do $U > $R/unique_last.txt 2>&1 && n=$((n+1)); done; say "unique tests $n/40"
(cd new && cargo test --release -p dovetail-db -p dovetail-storage -p dovetail-wal --features dovetail-db/failpoints --no-fail-fast > $R/failpoint_tests.txt 2>&1); say "failpoint tests rc $?"
(cd new && cargo build --release -p dovetail-pgwire --example hardening_suite && CARGO_TARGET_DIR=$V/tfp cargo build --release -p dovetail-pgwire --example hardening_suite --features dovetail-db/failpoints) > $R/build_suite.txt 2>&1; say "suite build rc $?"
mkdir -p r1 r2; H=$V/new/target/release/examples/hardening_suite
(cd r1; $H --mode durability --out-json $R/durability.json > $R/durability.txt 2>&1); say "durability rc $?"
(cd r2; $H --mode crash --failpoint-bin $V/tfp/release/examples/hardening_suite --out-json $R/crash.json > $R/crash.txt 2>&1); say "crash rc $?"
say DONE
