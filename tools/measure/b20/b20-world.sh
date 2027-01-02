#!/usr/bin/env bash
# B20: world-setup cost per fresh engine, cache ON vs OFF (the B8 186 ms claim).
#
#   b20-world.sh <artifact-dir> <out-dir> <url> [runs] [base-port]
#
# Each run is a fresh engine process (B8 method), navigated once through CDP
# (`tools/measure/cdp_scrape.mjs`). `KYVELIX_PHASE_LOG=1` makes the engine print
#   KY_PHASE nav=1 ... phase=world_stages ... total_ms=<world setup>
# to its own stderr, which is captured per run.
#
# Output <out-dir>/world.tsv:
#   ts  run  arm  world_total_ms  wall_ms  text_len  ok
set -u
ART=${1:?usage: b20-world.sh <artifact-dir> <out-dir> <url> [runs] [base-port]}
OUT=${2:?usage: b20-world.sh <artifact-dir> <out-dir> <url> [runs] [base-port]}
URL=${3:?usage: b20-world.sh <artifact-dir> <out-dir> <url> [runs] [base-port]}
RUNS=${4:-20}
PORT0=${5:-9600}
HERE=$(cd "$(dirname "$0")" && pwd)
DRIVER="$HERE/../cdp_scrape.mjs"
ENGINE="$ART/kyvelix"
[ -x "$ENGINE" ] || { echo "missing $ENGINE" >&2; exit 2; }
mkdir -p "$OUT"
TSV="$OUT/world.tsv"
printf 'ts\trun\tarm\tworld_total_ms\twall_ms\ttext_len\tok\n' > "$TSV"

arm_run() {  # arm idx port
  local arm=$1 i=$2 port=$3 log="$OUT/engine-$1-$2.log"
  local cache_env=(env -u KYVELIX_PRELUDE_CACHE)
  [ "$arm" = off ] && cache_env=(env KYVELIX_PRELUDE_CACHE=0)
  "${cache_env[@]}" KYVELIX_EXTRACTION_MODE=1 KYVELIX_PHASE_LOG=1 \
    "$ENGINE" --remote-debugging-port="$port" >/dev/null 2>"$log" &
  local ep=$!
  for _ in $(seq 1 60); do curl -sf "http://127.0.0.1:$port/json/version" >/dev/null && break; sleep 0.2; done
  local t0 t1 wall probe
  t0=$(date +%s%N)
  probe=$(node "$DRIVER" "$port" "$URL" 30000 2>/dev/null | tail -1)
  t1=$(date +%s%N)
  wall=$(python3 -c "print(f'{($t1-$t0)/1e6:.1f}')")
  kill "$ep" 2>/dev/null; wait "$ep" 2>/dev/null
  local world text ok
  world=$(grep -o 'phase=world_stages.*total_ms=[0-9.]*' "$log" | head -1 | sed 's/.*total_ms=//')
  text=$(printf '%s' "$probe" | python3 -c 'import json,sys
try:
    d=json.load(sys.stdin); e=d.get("extract") or {}
    print(e.get("text_len") or len(e.get("text") or ""), int(bool(d.get("ok"))))
except Exception:
    print("", 0)' | tr ' ' '\t')
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$i" "$arm" "${world:-NA}" "$wall" "$text" >> "$TSV"
  echo "done $arm run$i world=${world:-NA}ms wall=${wall}ms"
}

for i in $(seq 1 "$RUNS"); do
  arm_run on "$i" "$PORT0"
  arm_run off "$i" "$((PORT0 + 1))"
done
echo "rows: $(($(wc -l < "$TSV") - 1))"
