#!/bin/bash
# Repeat of core and scale with the C-ABI library, order new old old new.
V=/opt/dovetail-bench/val_f245187; R=$V/cabi; mkdir -p $R; cd $V
export HOME=/root RUSTUP_HOME=/root/.rustup CARGO_HOME=/root/.cargo PATH="/root/.cargo/bin:$PATH" CARGO_TERM_COLOR=never
while systemctl is-active -q dtcmp2 || systemctl is-active -q dtbis || systemctl is-active -q dtriv; do sleep 5; done
for v in new old; do (cd $v && cargo build --release -p dovetail-ffi > $R/build_$v.txt 2>&1); echo "$(date +%T) ffi $v rc $?" >> $R/progress.txt; done
n=0; for v in new old old new; do n=$((n+1)); for s in core scale; do DOVETAIL_FFI_LIB=$V/$v/target/release/libdovetail_ffi.so $v/target/release/examples/bench_harness --suite $s --rounds 3 --md $R/${s}_${v}_$n.md --json $R/${s}_${v}_$n.json > $R/${s}_${v}_$n.txt 2>&1; echo "$(date +%T) $s $v $n rc $?" >> $R/progress.txt; done; done
echo DONE >> $R/progress.txt