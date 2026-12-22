#!/bin/bash
V=/opt/dovetail-bench/val_f245187; R=$V/bis; mkdir -p $R; cd $V
export HOME=/root RUSTUP_HOME=/root/.rustup CARGO_HOME=/root/.cargo PATH="/root/.cargo/bin:/usr/local/bin:/usr/bin:/bin:$PATH" CARGO_TERM_COLOR=never
say(){ echo "$(date +%T) $*" >> $R/progress.txt; }
while systemctl is-active -q dtcmp2; do sleep 5; done
C="dfbee13 3ae77a6 99c723d ce79d1d e5e306b daaa21b addb4cd 9924d5e 72a4893 72eeefc ac63aea"; mkdir -p bsrc; tar xzf bis.tgz -C bsrc; cd bsrc
for c in $C; do tar xf $c.tar; mkdir -p p_$c/src/bin; tar -C p_$c -xf ../probes.tar Cargo.toml; cp ../p_new/src/bin/mixed.rs p_$c/src/bin/; sed -i "s#D:/Vibeprojects/dovetaildb#$V/bsrc/c_$c#" p_$c/Cargo.toml; (cd p_$c && cargo build --release > $R/build_$c.txt 2>&1); say "build $c rc $?"; done
for i in 1 2 3; do for c in 10c5937 $C f245187; do case $c in 10c5937) b=../p_r10c;; f245187) b=../p_new;; *) b=p_$c;; esac; $b/target/release/mixed $V/bsp >> $R/mixed_$c.txt 2>&1; done; done
say DONE