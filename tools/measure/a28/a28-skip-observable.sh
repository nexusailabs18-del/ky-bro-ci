#!/usr/bin/env bash
# A28: is the tier-0 JS-world skip observable in a shipped build?
#
#   a28-skip-observable.sh <artifact-dir> <url> [--port N] [--out DIR] [--timeout-ms MS]
#
# Prints three blocks for one page on one build:
#   1. operator path   `kyvelix scrape <url>` -> engine_reason / text_len / reason
#   2. CDP probe       Kyvelix.textFirstStats + Kyvelix.phaseTimings
#   3. phase log       the per-navigation `KY_PHASE nav=1` phase names, in order
#
# A tier-0 skip page on a build that skips the JS world shows no
# shim_load/script_eval/module_eval marks; a build that only skips the *script*
# still emits them (with dur 0). That difference is the observable.
set -u
ART=${1:?usage: a28-skip-observable.sh <artifact-dir> <url> [--port N] [--out DIR]}
URL=${2:?usage: a28-skip-observable.sh <artifact-dir> <url> [--port N] [--out DIR]}
shift 2
PORT=9500; OUT=""; TMO=30000
while [ $# -gt 0 ]; do case "$1" in
  --port) PORT=$2; shift 2;;
  --out) OUT=$2; shift 2;;
  --timeout-ms) TMO=$2; shift 2;;
  *) echo "unknown arg: $1" >&2; exit 2;;
esac; done
HERE=$(cd "$(dirname "$0")" && pwd)
[ -n "$OUT" ] && mkdir -p "$OUT"
ENGINE="$ART/kyvelix"
[ -x "$ENGINE" ] || { echo "missing $ENGINE" >&2; exit 2; }

echo "== build"
echo "artifact=$ART"
sha256sum "$ENGINE" | sed 's/^/sha256 /'

echo "== 1. operator path: kyvelix scrape"
KYVELIX_EXTRACTION_MODE=1 timeout 120 "$ENGINE" scrape --timeout-ms "$TMO" "$URL" \
  >/tmp/a28-scrape.out 2>/tmp/a28-scrape.err
python3 - <<'PY'
import json
d = json.loads(open('/tmp/a28-scrape.out').read().strip().splitlines()[0])
for k in ("url", "status", "engine", "engine_reason", "reason", "text_len", "elapsed_ms"):
    v = d.get(k)
    print(f"{k:14s}", repr(v) if k in ("engine_reason", "reason") else v)
PY
[ -n "$OUT" ] && { cp /tmp/a28-scrape.out "$OUT/scrape.txt"; cp /tmp/a28-scrape.err "$OUT/scrape.err"; }

echo "== 2. CDP probe: Kyvelix.textFirstStats + Kyvelix.phaseTimings"
KYVELIX_EXTRACTION_MODE=1 KYVELIX_PHASE_LOG=1 "$ENGINE" --remote-debugging-port="$PORT" \
  >/tmp/a28-engine.log 2>&1 &
EP=$!
for _ in $(seq 1 40); do curl -sf "http://127.0.0.1:$PORT/json/version" >/dev/null && break; sleep 0.25; done
node "$HERE/cdp_probe.mjs" "$PORT" "$URL" "$TMO" >/tmp/a28-probe.json 2>&1
kill "$EP" 2>/dev/null; wait "$EP" 2>/dev/null
python3 - <<'PY'
import json
d = json.load(open('/tmp/a28-probe.json'))
st = d.get('textFirstStats') or {}
pt = d.get('phaseTimings') or {}
ex = d.get('extract') or {}
print("extract.ok           ", d.get("ok"))
print("extract.text_len     ", ex.get("text_len"))
print("stats.skipped        ", st.get("skipped"))
print("stats.reason         ", st.get("reason"))
print("stats.scripts        ", st.get("scripts"))
print("stats.tier0_chars    ", st.get("tier0_chars"))
print("stats.t_first_text_ms", st.get("t_first_text_ms"))
print("phases.realmsCreated ", pt.get("realmsCreated"))
print("phases.hydrationMs   ", pt.get("hydrationMs"))
print("phases.framesSkipped ", pt.get("framesSkipped"))
print("phases.names         ", ",".join(p.get("name", "") for p in pt.get("phases", [])))
PY

echo "== 3. engine phase log (KY_PHASE nav=1)"
echo "nav1_phases=$(grep -o 'KY_PHASE nav=1 .*phase=[a-z_]*' /tmp/a28-engine.log | sed 's/.*phase=//' | paste -sd, -)"
echo "world_stages_lines=$(grep -c 'phase=world_stages' /tmp/a28-engine.log)"
[ -n "$OUT" ] && { cp /tmp/a28-engine.log "$OUT/engine.log"; cp /tmp/a28-probe.json "$OUT/probe.json"; }
exit 0
