#!/bin/bash
# Short validation: about 40 minutes. Everything under /opt/dovetail-bench/val_f245187.
cd /opt/dovetail-bench/val_f245187; export HOME=/root RUSTUP_HOME=/root/.rustup CARGO_HOME=/root/.cargo PATH="/root/.cargo/bin:/usr/local/bin:/usr/bin:/bin:$PATH"; export CARGO_TERM_COLOR=never; R=/opt/dovetail-bench/val_f245187/res; mkdir -p $R
say(){ echo "$(date +%T) $*" >> $R/progress.txt; }
say "start $(nproc) cpus $(rustc --version)"
cp hardening_suite.rs new/crates/dovetail-pgwire/examples/
for v in new e68 r10c; do mkdir -p p_$v; tar -C p_$v -xf probes.tar; sed -i "s#D:/Vibeprojects/dovetaildb#/opt/dovetail-bench/val_f245187/$v#" p_$v/Cargo.toml; done
(cd r10c && true); for b in p_e68 p_r10c; do (cd $b/src/bin; ls | grep -vE '^(perf|iperf|mixed).rs$' | xargs rm -f); done
(cd new && cargo test --release --workspace --no-fail-fast > $R/workspace.txt 2>&1); say "workspace rc $?"
(cd new && cargo test --release -p dovetail-db -p dovetail-storage -p dovetail-wal --features dovetail-db/failpoints --no-fail-fast > $R/failpoint_tests.txt 2>&1); say "failpoint tests rc $?"
(cd new && cargo build --release -p dovetail-pgwire --example hardening_suite && CARGO_TARGET_DIR=/opt/dovetail-bench/val_f245187/tfp cargo build --release -p dovetail-pgwire --example hardening_suite --features dovetail-db/failpoints) > $R/build_suite.txt 2>&1; say "suite build rc $?"
for v in new e68 r10c; do (cd p_$v && cargo build --release --bins > $R/build_$v.txt 2>&1); say "probes $v rc $?"; done
H=/opt/dovetail-bench/val_f245187/p_new/target/release
mkdir -p r1 r2; S=/opt/dovetail-bench/val_f245187/new/target/release/examples/hardening_suite
(cd r1; $S --mode durability --out-json $R/durability.json > $R/durability.txt 2>&1); say "durability rc $?"
(cd r2; $S --mode crash --failpoint-bin /opt/dovetail-bench/val_f245187/tfp/release/examples/hardening_suite --out-json $R/crash.json > $R/crash.txt 2>&1); say "crash rc $?"
A=$(ls -t new/target/release/deps/alter_table-* | grep -v '\.d$' | head -1)
ALTER_SEEDS=10000..16000 $A random > $R/alter_seeds.txt 2>&1; say "alter 6000 seeds rc $?"
for p in "snap $PWD/d1" "post $PWD/d1" "idx2 $PWD/d1" "conc $PWD/d2 1.5" "e2e $PWD/d3 4"; do set -- $p; n=$1; shift; $H/$n "$@" > $R/$n.txt 2>&1; say "$n rc $?"; done
$H/txck $PWD/p1 ckpt 20 > $R/txck.txt 2>&1; say "txck ckpt rc $?"; $H/txck $PWD/p1 ddl 8 >> $R/txck.txt 2>&1; say "txck ddl rc $?"
$H/probe $PWD/p2 ddl1 20 > $R/probe.txt 2>&1; say "probe ddl rc $?"; $H/probe $PWD/p2 vac 20 >> $R/probe.txt 2>&1; say "probe vac rc $?"
for i in 1 2 3 4 5; do for v in r10c e68 new; do for x in perf iperf mixed; do b=/opt/dovetail-bench/val_f245187/p_$v/target/release/$x; [ -x $b ] && $b $PWD/sp >> $R/speed_$v.txt 2>&1; done; done; done; say "speed rc $?"
say DONE
