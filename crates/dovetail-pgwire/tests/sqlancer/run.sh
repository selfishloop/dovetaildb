#!/bin/bash
# SQLancer (https://github.com/sqlancer/sqlancer, MIT) against the server: random databases and queries, and checks
# that find wrong answers without a second database. Needs git, Maven, a JDK (11 or later) and psql.
#
# Usage: run.sh <server program> <folder for the results> [seconds for each check, 60] [seed]
#   SQLANCER=<folder>  where SQLancer is fetched and built once (default: ~/.cache/dovetaildb-sqlancer)
#   CHECKS="WHERE …"   only these checks
#   CONTROL=<port>     PostgreSQL on this port instead of the server, user and password from PGUSER and PGPASSWORD.
#                      It needs a database `test`. What PostgreSQL fails too is no fault of ours.
#
# The patch leaves out what DovetailDB does not have, collects refused statements, and repairs PQS, which took an empty
# answer for a found row. Deliberate mistakes that the checks found: NOT NULL is true (WHERE, HAVING,
# QUERY_PARTITIONING, PQS), `>=` on an index loses the first value (WHERE, NOREC). FUZZER only looks for crashes.
#
# The exit code is 0 only if no check found a wrong answer and the server never ended. Statements that the server
# refuses do not fail the run; `refused.txt` counts them, because a new line there can be a mistake of ours.
COMMIT=a513c87781ed879e5aae6bc78f8b6c6056bd7a99
HERE=$(cd "$(dirname "$0")" && pwd)
[ $# -ge 2 ] || { sed -n '2,18s/^# \{0,1\}//p' "$0"; exit 2; }
BIN=$(realpath "$1"); mkdir -p "$2"; R=$(cd "$2" && pwd); SECONDS_EACH=${3:-60}; SEED=${4:-$(date +%s)}
[ -z "$(ls -A "$R")" ] || { echo "$R is not empty"; exit 2; }

L=${SQLANCER:-$HOME/.cache/dovetaildb-sqlancer}
WANTED="$COMMIT $(sha256sum < "$HERE/dovetaildb.patch")"
if [ "$(cat "$L/built" 2>/dev/null)" != "$WANTED" ]; then
  mkdir -p "$L" && cd "$L" || exit 2
  [ -d .git ] || { git init -q && git remote add origin https://github.com/sqlancer/sqlancer; }
  git fetch -q --depth 1 origin $COMMIT && git checkout -qf $COMMIT && git apply "$HERE/dovetaildb.patch" || exit 2
  mvn -q -B package -DskipTests > build.txt 2>&1 || { tail -20 build.txt; exit 2; }
  echo "$WANTED" > built
fi

if [ -n "$CONTROL" ]; then
  PORT=$CONTROL; NAME=${PGUSER:-postgres}; WORD=$PGPASSWORD
else
  PORT=15440; NAME=postgres; WORD=sqlancer_only; mkdir "$R/db"
fi
start() {
  "$BIN" "$R/db/x.dtdb" --port $PORT --password $WORD >> "$R/server.txt" 2>&1 & SERVER=$!
  for _ in $(seq 100); do PGPASSWORD=$WORD psql -h 127.0.0.1 -p $PORT -U $NAME -d dovetail -qc "SELECT 1" > /dev/null 2>&1 && return; sleep 0.1; done
  echo "the server does not answer"; exit 2
}
if [ -z "$CONTROL" ]; then
  start; trap 'kill $SERVER 2>/dev/null' EXIT
  PGPASSWORD=$WORD psql -h 127.0.0.1 -p $PORT -U $NAME -d dovetail -qc "CREATE DATABASE test" || exit 2
fi

echo "seed $SEED, $SECONDS_EACH s for each check"; FAILED=0
for check in ${CHECKS:-WHERE NOREC HAVING QUERY_PARTITIONING PQS FUZZER}; do
  mkdir "$R/$check"; cd "$R/$check" || exit 2
  timeout $((SECONDS_EACH + 120)) java -Xmx2g -jar "$L/target/sqlancer-2.0.0.jar" --num-threads 3 --timeout-seconds "$SECONDS_EACH" \
    --num-tries 200 --num-queries 3000 --random-seed "$SEED" --host 127.0.0.1 --port $PORT --username "$NAME" --password "$WORD" \
    postgres --test-collations false --oracle $check > out.txt 2>&1
  code=$?; found=$(ls logs/postgres/*.log 2>/dev/null | grep -vc -- '-cur\.log$'); n=$(grep -o 'Executed [0-9]*' out.txt | tail -1 | cut -c10-)
  state=PASS; { [ $code = 0 ] && [ "$found" = 0 ] && [ "${n:-0}" -gt 0 ]; } || state=FAIL
  if [ -z "$CONTROL" ] && ! kill -0 $SERVER 2>/dev/null; then state="FAIL, the server ended"; start; fi
  [ "$state" = PASS ] || FAILED=1
  echo "$check: $state, ${n:-0} queries, $found found (exit $code)"
done
[ -n "$CONTROL" ] || grep -s VmHWM /proc/$SERVER/status
cat "$R"/*/errors.tsv 2>/dev/null | cut -f1,2 | sed -E 's/"[^"]*"/"?"/g; s/ Position: [0-9]+//; s/ +$//' | sort | uniq -c | sort -rn > "$R/refused.txt"
exit $FAILED
