#!/usr/bin/env bash
# B20: 13-site corpus latency, world-setup cache ON vs OFF, fresh engine per URL.
#
#   b20-corpus.sh <artifact-dir> <out-dir> [passes] [corpus-file]
#
# Arms:
#   on  — default (`KYVELIX_PRELUDE_CACHE` unset = enabled, disk tier warm)
#   off — `KYVELIX_PRELUDE_CACHE=0` (legacy direct-eval world setup)
#
# One `kyvelix scrape` process per URL per pass, so every sample pays a fresh
# world setup (the B8 condition). Output: <out-dir>/rows.tsv
#   ts  run_id  arm  pass  url  status  elapsed_ms  t_first_text_ms  text_len  engine  error
set -u
ART=${1:?usage: b20-corpus.sh <artifact-dir> <out-dir> [passes] [corpus]}
OUT=${2:?usage: b20-corpus.sh <artifact-dir> <out-dir> [passes] [corpus]}
PASSES=${3:-5}
CORPUS=${4:-$(dirname "$0")/corpus.txt}
ENGINE="$ART/kyvelix"
[ -x "$ENGINE" ] || { echo "missing $ENGINE" >&2; exit 2; }
mkdir -p "$OUT"
TSV="$OUT/rows.tsv"
printf 'ts\trun_id\tarm\tpass\turl\tstatus\telapsed_ms\tt_first_text_ms\ttext_len\tengine\terror\n' > "$TSV"

one_url=$(mktemp)
trap 'rm -f "$one_url"' EXIT

run_arm() {  # arm pass url
  local arm=$1 pass=$2 url=$3
  printf '%s\n' "$url" > "$one_url"
  local cache_env=(env -u KYVELIX_PRELUDE_CACHE)
  [ "$arm" = off ] && cache_env=(env KYVELIX_PRELUDE_CACHE=0)
  local ts run_id out
  ts=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  run_id="b20-${arm}-p${pass}-$(echo "$url" | sed 's#https\?://##; s#[/.]#_#g')"
  out=$("${cache_env[@]}" KYVELIX_EXTRACTION_MODE=1 timeout 90 "$ENGINE" scrape \
        --urls-file "$one_url" --concurrency 1 --timeout-ms 45000 --retries 0 2>/dev/null \
        | head -1)
  printf '%s\n' "$out" | python3 -c '
import json, sys
ts, run_id, arm, p, url = sys.argv[1:6]
line = sys.stdin.read().strip()
try:
    d = json.loads(line)
except Exception:
    d = {}
print("\t".join([ts, run_id, arm, p, url, str(d.get("status")), str(d.get("elapsed_ms")),
                 str(d.get("t_first_text_ms")), str(d.get("text_len")),
                 str(d.get("engine")), str(d.get("error"))]))
' "$ts" "$run_id" "$arm" "$pass" "$url" >> "$TSV"
}

# warm the disk cache once per arm (discarded)
echo "warm-up: $(head -1 "$CORPUS")"
run_arm on 0 "$(head -1 "$CORPUS")"
run_arm off 0 "$(head -1 "$CORPUS")"

for pass in $(seq 1 "$PASSES"); do
  for arm in on off; do
    while read -r url; do
      [ -n "$url" ] || continue
      run_arm "$arm" "$pass" "$url"
      echo "done $arm p$pass $url"
    done < "$CORPUS"
  done
done
echo "rows: $(($(wc -l < "$TSV") - 1))"
