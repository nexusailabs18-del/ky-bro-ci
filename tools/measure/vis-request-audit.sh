#!/usr/bin/env bash
# B7 — what does extraction mode still fetch and still compute?
#
#   tools/measure/vis-request-audit.sh [--artifact DIR] [--pages "a.html b.html"] [--arms "extract nofetch"]
#
# Per page and arm: the exact HTTP requests the engine made (from the fixture
# server log), the engine's own CPU time (utime+stime from /proc before it is
# killed), wall time of the driver, and the extracted text length.
set -u
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../.." && pwd)"
ARTIFACT="/workspace/subagents/artifact-pin5"
PAGES=(same-origin.html tier0-hides.html hidden-mechs.html tier0-heavy.html over-cap.html cross-origin.html escalating-shell.html)
ARMS=(extract nofetch realgeom)
while [ $# -gt 0 ]; do
  case "$1" in
    --artifact) ARTIFACT="${2:?}"; shift 2 ;;
    --pages) read -r -a PAGES <<<"${2:?}"; shift 2 ;;
    --arms) read -r -a ARMS <<<"${2:?}"; shift 2 ;;
    *) printf 'unknown argument: %s\n' "$1" >&2; exit 2 ;;
  esac
done
ENGINE="$ARTIFACT/kyvelix"
DRIVER="$SCRIPT_DIR/cdp_scrape.mjs"
SERVER="$REPO/tools/vis-fixtures/serve.py"
for f in "$ENGINE" "$DRIVER" "$SERVER"; do [ -f "$f" ] || { echo "missing $f" >&2; exit 3; }; done

free_port() { python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()'; }
P1="$(free_port)"; P2="$(free_port)"
TMP="$(mktemp -d)"; SRV_LOG="$TMP/server.log"
python3 "$SERVER" --dir "$REPO/tools/vis-fixtures" --primary-port "$P1" --alt-port "$P2" >"$SRV_LOG" 2>&1 &
SRV_PID=$!
cleanup() { kill "$SRV_PID" 2>/dev/null; }
trap cleanup EXIT
for _ in $(seq 1 100); do curl -sf -o /dev/null "http://127.0.0.1:$P1/same-origin.html" && break; sleep 0.1; done

arm_env() {
  case "$1" in
    extract)  printf '%s\n' "KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1" ;;
    nofetch)  printf '%s\n' "KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_FETCH_CSS=0 KYVELIX_VIS_DEBUG=1" ;;
    realgeom) printf '%s\n' "KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 KYVELIX_SCRAPE_STUB_GEOMETRY=0" ;;
    profile)  printf '%s\n' "KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1" ;;
    full)     printf '%s\n' "KYVELIX_VIS_FETCH_CSS=0" ;;
    *) return 1 ;;
  esac
}

printf 'page\tarm\trequests\tn_req\ttext_len\tcpu_ms\twall_ms\tskip\tsheet_bytes\tfetch_ms\tapply_ms\tnodes\tpruned\tvis_hidden\n'
for arm in "${ARMS[@]}"; do
  ENVS="$(arm_env "$arm")" || { echo "unknown arm: $arm" >&2; exit 2; }
  for page in "${PAGES[@]}"; do
    url="http://127.0.0.1:$P1/$page"
    Q="$(free_port)"
    eng_log="$TMP/$page.$arm.engine.log"
    before=$(wc -l <"$SRV_LOG")
    # shellcheck disable=SC2086
    env $ENVS "$ENGINE" --remote-debugging-port="$Q" >"$eng_log" 2>&1 &
    eng_pid=$!
    ready=0
    for _ in $(seq 1 150); do curl -sf -o /dev/null "http://127.0.0.1:$Q/json/version" && { ready=1; break; }; sleep 0.1; done
    [ "$ready" = 1 ] || { echo "engine failed to start ($page/$arm)" >&2; exit 4; }
    t0=$(date +%s%N)
    node "$DRIVER" "$Q" "$url" 20000 >"$TMP/$page.$arm.json" 2>"$TMP/$page.$arm.node.err"
    t1=$(date +%s%N)
    cpu_ticks=$(awk '{print $14+$15}' "/proc/$eng_pid/stat" 2>/dev/null || echo 0)
    kill "$eng_pid" 2>/dev/null; wait "$eng_pid" 2>/dev/null
    after=$(wc -l <"$SRV_LOG")
    paths=$(sed -n "$((before + 1)),${after}p" "$SRV_LOG" | grep -o 'GET /[^ ]*' | sed 's/GET //' | paste -sd, -)
    nreq=$(printf '%s' "$paths" | tr ',' '\n' | grep -c .)
    skip=$(grep -o '\[WKA36\] vis url=[^ ]* .*skip=[^ ]*' "$eng_log" | head -1 | sed 's/.*skip=//'); [ -n "$skip" ] || skip=-
    tlen=$(python3 - "$TMP/$page.$arm.json" <<'PY'
import json,sys
try:
    d=json.load(open(sys.argv[1])); x=d.get("extract") or d
    print(len(x.get("text") or ""))
except Exception:
    print("-")
PY
)
    line=$(grep -o '\[WKA36\] vis url=[^ ]* .*skip=[^ ]*' "$eng_log" | head -1 | tr -d '\n')
    fld() { printf '%s' "$line" | sed -n "s/.* $1=\([^ ]*\).*/\1/p"; }
    sbytes=$(fld bytes); [ -n "$sbytes" ] || sbytes=-
    fms=$(fld fetch_ms); [ -n "$fms" ] || fms=-
    ams=$(fld apply_ms); [ -n "$ams" ] || ams=-
    nodes=$(fld nodes); [ -n "$nodes" ] || nodes=-
    pruned=$(fld pruned); [ -n "$pruned" ] || pruned=-
    vhid=$(fld vis_hidden); [ -n "$vhid" ] || vhid=-
    cpu_ms=$(awk -v t="$cpu_ticks" 'BEGIN{printf "%.1f", t*10.0}')
    wall_ms=$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.1f", (b-a)/1e6}')
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$page" "$arm" "${paths:--}" "$nreq" "$tlen" "$cpu_ms" "$wall_ms" "$skip" "$sbytes" "$fms" "$ams" "$nodes" "$pruned" "$vhid"
  done
done
