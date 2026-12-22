#!/bin/bash
# DovetailDB (new and 1558138) vs PostgreSQL 18 and SQLite, after the validation has finished.
V=/opt/dovetail-bench/val_f245187; O=/opt/dovetail-bench/cross_platform; R=$V/cmp; mkdir -p $R; cd $V
export HOME=/root RUSTUP_HOME=/root/.rustup CARGO_HOME=/root/.cargo PATH="/root/.cargo/bin:/usr/local/bin:/usr/bin:/bin:$PATH" CARGO_TERM_COLOR=never
say(){ echo "$(date +%T) $*" >> $R/progress.txt; }
say "waiting for the validation"
while systemctl is-active -q dtval; do sleep 5; done
mkdir -p old && tar -xzf $O/dovetaildb_1558138.tar.gz -C old; ls old >> $R/progress.txt
for v in new old; do cp $O/pg18_and_scaling_bench.rs $v/crates/dovetail-pgwire/examples/; done
for v in new old; do (cd $v && unset CARGO_TARGET_DIR && cargo build --release -p dovetail-pgwire --bin dovetail-pgwire --example pg18_and_scaling_bench && cargo build --release -p dovetail-db --example bench_harness) > $R/build_$v.txt 2>&1; say "build $v rc $?"; done
systemctl start postgresql; sleep 2
sudo -u postgres psql -p 15432 -c "SELECT version(); SHOW fsync; SHOW synchronous_commit; SHOW full_page_writes; SHOW shared_buffers;" > $R/pg_settings.txt 2>&1
pg(){ $2/target/release/examples/pg18_and_scaling_bench --mode pg18-4v --server-bin $2/target/release/dovetail-pgwire --pg-addr 127.0.0.1:15432 --pg-user postgres --pg-pass dt_secret --pg-db dovetail --out-json $R/pg_$1_$3.json > $R/pg_$1_$3.txt 2>&1; say "pg $1 round $3 rc $?"; }
for i in 1 2 3; do if [ $((i%2)) = 1 ]; then pg new $V/new $i; pg old $V/old $i; else pg old $V/old $i; pg new $V/new $i; fi; done
sq(){ $2/target/release/examples/bench_harness --suite all --rounds 3 --md $R/sqlite_$1.md --json $R/sqlite_$1.json > $R/sqlite_$1.txt 2>&1; say "sqlite $1 rc $?"; }
sq new $V/new; sq old $V/old
say DONE