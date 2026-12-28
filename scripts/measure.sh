#!/usr/bin/env bash
# Measure hexfire against an idle baseline: GPU utilisation and power, CPU of one core, draws/s.
# Usage: scripts/measure.sh bench|wall|desk
#   bench  hexfire --bench 30 (offscreen)
#   wall   wallpaper --server off --no-pause --busy
#   desk   wallpaper with default flags; refuses to run while i3lock runs
# Env: HEXFIRE=path to the binary (default: the release build in the hexfire checkout).
# Takes about 50 s. Only the PID this script started is ever signalled.
set -u

BASE_SECS=20
RUN_SECS=30
MODE=${1:-}
H=${HEXFIRE:-$(dirname "$0")/../target/release/hexfire}

case $MODE in
  bench) ARGS=(--bench 30) ;;
  wall) ARGS=(--server off --no-pause --busy --stats 2) ;;
  desk)
    if pgrep -x i3lock >/dev/null; then
      echo "measure: desk: i3lock is running; refusing to measure the locked desktop" >&2
      exit 1
    fi
    ARGS=(--stats 2) ;;
  *) echo "usage: $0 bench|wall|desk" >&2; exit 2 ;;
esac

if [ ! -x "$H" ]; then
  echo "measure: no executable at $H" >&2
  exit 2
fi
if pgrep -x hexfire >/dev/null; then
  echo "measure: a hexfire is already running; stop it first" >&2
  exit 1
fi

WORK=$(mktemp -d) || exit 2
PID=""
cleanup() {
  if [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null; then
    kill -TERM "$PID" 2>/dev/null
    wait "$PID" 2>/dev/null
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# sample SECS PID FILE: one line per second, "util,power,cpu_ticks"; ticks -1 once PID is gone.
sample() {
  local secs=$1 pid=$2 file=$3 i line util power ticks st
  : > "$file"
  for ((i = 0; i < secs; i++)); do
    line=$(nvidia-smi -i 0 --query-gpu=utilization.gpu,power.draw --format=csv,noheader,nounits 2>/dev/null | tr -d ' ' | head -n 1)
    IFS=, read -r util power <<< "$line"
    ticks=-1
    if [ -n "$pid" ] && st=$(cat "/proc/$pid/stat" 2>/dev/null); then
      # utime and stime are fields 14 and 15; after the ") " that ends the comm field they are 12 and 13.
      ticks=$(awk '{ print $12 + $13 }' <<< "${st##*) }")
    fi
    echo "${util:-nan},${power:-nan},${ticks:--1}" >> "$file"
    sleep 1
  done
}

# mean_gpu FILE: "util power" means over the samples that have numbers.
mean_gpu() {
  awk -F, '$1 != "nan" && $2 != "nan" { u += $1; p += $2; n++ }
           END { if (n) printf "%.1f %.1f", u / n, p / n; else print "nan nan" }' "$1"
}

echo "measure: $MODE: ${BASE_SECS}s idle baseline, then ${RUN_SECS}s of: $H ${ARGS[*]}" >&2
sample "$BASE_SECS" "" "$WORK/base.csv"

LOG=$WORK/run.log
t0=$(date +%s.%N)
"$H" "${ARGS[@]}" > "$LOG" 2>&1 &
PID=$!
sample "$RUN_SECS" "$PID" "$WORK/run.csv"
t1=$(date +%s.%N)

if kill -0 "$PID" 2>/dev/null; then
  kill -TERM "$PID" 2>/dev/null
fi
wait "$PID"
RC=$?
PID=""
ELAPSED=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.2f", b - a }')

read -r BU BP <<< "$(mean_gpu "$WORK/base.csv")"
read -r RU RP <<< "$(mean_gpu "$WORK/run.csv")"
TICK=$(getconf CLK_TCK)
read -r T0 T1 <<< "$(awk -F, '$3 >= 0 { if (!n) f = $3; l = $3; n++ }
                              END { if (n > 1) print f, l; else print "nan nan" }' "$WORK/run.csv")"
CPU=$(awk -v a="$T0" -v b="$T1" -v t="$TICK" -v e="$ELAPSED" \
      'BEGIN { if (a == "nan") print "nan"; else printf "%.2f", (b - a) / t / e * 100 }')

# draws_s: the first stats line covers start-up, so it is dropped when there are three or more.
DRAWS=$(grep -o 'draws_s=[0-9.]*' "$LOG" | cut -d= -f2 |
        awk '{ v[NR] = $1 } END {
               s = 0; n = 0; st = (NR >= 3) ? 2 : 1
               for (i = st; i <= NR; i++) { s += v[i]; n++ }
               if (n) printf "%.2f", s / n; else print "nan" }')

GPU_OK=no
case $BU$BP$RU$RP in
  *nan*) ;;
  *) awk -v bu="$BU" -v ru="$RU" -v bp="$BP" -v rp="$RP" \
       'BEGIN { exit !(ru - bu <= 8 && rp - bp <= 12) }' && GPU_OK=yes ;;
esac

VERDICT=FAIL
case $DRAWS$CPU in
  *nan*) ;;
  *) [ "$RC" -eq 0 ] && awk -v d="$DRAWS" -v c="$CPU" \
       'BEGIN { exit !(d >= 29 && d <= 31 && c < 5) }' && VERDICT=PASS ;;
esac

echo "mode=$MODE elapsed=${ELAPSED}s exit=$RC"
printf 'baseline  gpu_util=%s%%  power_w=%s\n' "$BU" "$BP"
printf 'run       gpu_util=%s%%  power_w=%s\n' "$RU" "$RP"
echo "cpu_pct=$CPU  draws_s=$DRAWS  gpu_ok=$GPU_OK"
grep -E 'draws_s|pause=' "$LOG" | tail -n 2
echo "$VERDICT"
[ "$VERDICT" = PASS ]
