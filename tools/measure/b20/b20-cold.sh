#!/usr/bin/env bash
# B20 control: cache ENABLED but the disk tier empty and wiped before every run.
# If the ON-arm win comes from disk-cache hits, this arm should look like OFF.
#
#   b20-cold.sh <artifact-dir> <out-dir> <url> [runs] [base-port]
set -u
ART=${1:?usage: b20-cold.sh <artifact-dir> <out-dir> <url> [runs] [base-port]}
OUT=${2:?usage: b20-cold.sh <artifact-dir> <out-dir> <url> [runs] [base-port]}
URL=${3:?usage: b20-cold.sh <artifact-dir> <out-dir> <url> [runs] [base-port]}
RUNS=${4:-8}
PORT0=${5:-9660}
HERE=$(cd "$(dirname "$0")" && pwd)
DRIVER="$HERE/../cdp_scrape.mjs"
ENGINE="$ART/kyvelix"
COLD=/tmp/b20/cold-cache
mkdir -p "$OUT"
TSV="$OUT/cold.tsv"
printf 'ts\trun\tarm\tworld_total_ms\twall_ms\n' > "$TSV"
for i in $(seq 1 "$RUNS"); do
  rm -rf "$COLD"; mkdir -p "$COLD"
  log="$OUT/engine-cold-$i.log"
  env -u KYVELIX_PRELUDE_CACHE KYVELIX_PRELUDE_CACHE_DIR="$COLD" \
      KYVELIX_EXTRACTION_MODE=1 KYVELIX_PHASE_LOG=1 \
      "$ENGINE" --remote-debugging-port="$PORT0" >/dev/null 2>"$log" &
  ep=$!
  for _ in $(seq 1 60); do curl -sf "http://127.0.0.1:$PORT0/json/version" >/dev/null && break; sleep 0.2; done
  node "$DRIVER" "$PORT0" "$URL" 30000 >/dev/null 2>&1
  kill "$ep" 2>/dev/null; wait "$ep" 2>/dev/null
  world=$(grep -o 'phase=world_stages.*total_ms=[0-9.]*' "$log" | head -1 | sed 's/.*total_ms=//')
  printf '%s\t%s\tcold\t%s\t\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$i" "${world:-NA}" >> "$TSV"
  echo "done cold run$i world=${world:-NA}ms"
done
