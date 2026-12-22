#!/usr/bin/env bash
# Recheck on HEAD 10c5937: 3-way A/B (1558138 / 53cefed / 10c5937), dirty-checkpoint A/B, ENOSPC x3.
set -uo pipefail
export HOME=/root RUSTUP_HOME=/root/.rustup CARGO_HOME=/root/.cargo
export PATH="/root/.cargo/bin:/snap/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
ulimit -n 65536
W=/opt/dovetail-bench/recheck_10c5937
OUT=$W/out
mkdir -p "$OUT/ab" "$OUT/dckpt"
exec > >(tee -a "$OUT/orchestrator.log") 2>&1
st() { echo "$1" | tee -a "$OUT/stage_status.txt"; }
die() { st "FATAL=$1"; touch "$OUT/.failed"; exit 1; }
echo "START $(date -u +%FT%TZ)"

H10=/opt/dovetail-bench/hardening_10c5937
H53=/opt/dovetail-bench/hardening_53cefed
SUITE=$H10/hardening_suite.rs
echo "f97c84fce1e55d7033e1986b47821afff12b7cff90bef83bf92ec7cf3194f7ec  $H10/dovetaildb-10c5937.tar.gz
3ef713b55b8aa06ec595b47d479406d56a1d5fb21e21eef890b6896da99f7be2  $H53/dovetaildb-53cefed.tar.gz
31f17710fbcdfb1f4da4cd49a898317cbb165ddf5a02006d10ada4bf163dfb87  $SUITE" | sha256sum -c || die source_sha_mismatch

for v in 10c5937 53cefed; do
  S=$W/src_$v; rm -rf "$S"; mkdir -p "$S"
  tar -xzf /opt/dovetail-bench/hardening_$v/dovetaildb-$v.tar.gz -C "$S" || die "untar_$v"
  cp "$SUITE" "$S/crates/dovetail-pgwire/examples/hardening_suite.rs"
  (cd "$S" && export CARGO_TARGET_DIR=$W/target_$v \
    && cargo build --release -p dovetail-pgwire --bin dovetail-pgwire --example hardening_suite \
    && cargo build --release -p dovetail-db --example bench_harness) || die "build_$v"
done
T0=$H53/target_1558138
[ -x $T0/release/dovetail-pgwire ] && [ -x $T0/release/examples/bench_harness ] || die baseline_1558138_missing
declare -A TD=([v155]=$T0 [v53c]=$W/target_53cefed [v10c]=$W/target_10c5937)
CLIENT=$W/target_10c5937/release/examples/hardening_suite
{
  echo "utc=$(date -u +%FT%TZ)"; uname -a; rustc --version; echo "vcpus=$(nproc)"; free -m | sed -n 2p
  findmnt -T /tmp -o TARGET,SOURCE,FSTYPE; df -h / | tail -1
  for v in v155 v53c v10c; do sha256sum ${TD[$v]}/release/dovetail-pgwire ${TD[$v]}/release/examples/bench_harness; done
} > "$OUT/env.txt" 2>&1
systemctl stop postgresql 2>/dev/null || true

echo "--- AB pgwire + open loop: 6 rounds, all 6 orderings ---"
orders=("v155 v53c v10c" "v53c v10c v155" "v10c v155 v53c" "v10c v53c v155" "v155 v10c v53c" "v53c v155 v10c")
f=0; r=0
for o in "${orders[@]}"; do r=$((r+1))
  for v in $o; do
    "$CLIENT" --mode ab-pgwire --server-bin ${TD[$v]}/release/dovetail-pgwire --tag "${v}_r$r" --out-json "$OUT/ab/pgw_${v}_r$r.json" || f=$((f+1))
  done
  for v in $o; do
    ${TD[$v]}/release/examples/bench_harness --suite p1 --only p1_steady_state_openloop --rounds 1 --json "$OUT/ab/ol_${v}_r$r.json" || f=$((f+1))
  done
done
st "ab_failures=$f"

echo "--- AB dirty checkpoint: 4 alternating rounds ---"
f=0
for r in 1 2 3 4; do
  if [ $((r % 2)) = 1 ]; then o="53cefed 10c5937"; else o="10c5937 53cefed"; fi
  for v in $o; do
    echo "== dckpt $v r$r"
    $W/target_$v/release/examples/hardening_suite --mode dirty-ckpt --out-json "$OUT/dckpt/dckpt_${v}_r$r.json" || f=$((f+1))
  done
done
st "dckpt_failures=$f"

echo "--- ENOSPC on isolated 8 MiB tmpfs: 3 runs on HEAD ---"
M=/tmp/dt_diskfull_mnt; mkdir -p $M
for r in 1 2 3; do
  umount $M 2>/dev/null || true
  if mount -t tmpfs -o size=8m tmpfs $M; then
    "$CLIENT" --mode diskfull --mount-dir $M --out-json "$OUT/s4b_diskfull_r$r.json"; st "diskfull_r${r}_rc=$?"
    umount $M || true
  else st "diskfull_r${r}=ENVIRONMENT_BLOCKED"; fi
done
(cd "$OUT" && find . -type f ! -name SHA256SUMS.txt ! -name orchestrator.log -print0 | sort -z | xargs -0 sha256sum > SHA256SUMS.txt)
chmod -R a+rX "$W"
echo "DONE $(date -u +%FT%TZ)"
touch "$OUT/.done"
