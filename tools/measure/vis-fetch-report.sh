#!/usr/bin/env bash
# vis-fetch-report.sh — measure KYVELIX_VIS_FETCH_CSS cost on a shipped artifact.
#
# For each page and each arm (off / on), start a fresh shipped `kyvelix`
# engine, navigate the page over CDP, capture:
#   * the engine's native `Kyvelix.extract` reply (text_len, tier0_chars,
#     stop_reason, text_source), and
#   * the engine's own `[WKA36] vis ...` stderr line (sheets_fetched, fetch_ms,
#     skip_reason — the last one is the gate verdict, e.g. tier0-escalate),
# then print one row per arm.
#
# The engine is driven directly because the shipped `kyvelix-scrape` and
# `kyvelix scrape` parents capture the child engine's stderr into a bounded
# tail and never print it on success, so `VisStats::debug_line` is unreachable
# through them (see README.md, "Why the engine is driven directly").
#
# Usage:
#   vis-fetch-report.sh --artifact DIR --base-url URL [PAGE ...] [options]
#
# Options:
#   --artifact DIR      dir containing the shipped `kyvelix` engine (required)
#   --base-url URL      origin serving the pages, e.g. http://127.0.0.1:18080
#   --pages-file FILE   read page paths from FILE (one per line, # comments)
#   --out DIR           write per-run logs + report.{md,tsv} here
#                       (default: ./vis-fetch-report.<UTC timestamp>)
#   --runs N            independent fresh-engine runs per (page, arm) (default 1)
#   --empty-arm         also measure `KYVELIX_VIS_FETCH_CSS=` (empty = ON trap)
#   --timeout-ms MS     per-CDP-call / navigation bound (default 20000)
#   --fetch-env NAME    env var the ON arm sets to enable the vis fetch
#                       (default KYVELIX_VIS_FETCH_CSS; a wrong name makes the
#                        positive control fail loudly)
#   --control-page P    page that MUST fetch on the ON arm (default same-origin.html)
#   --no-control        skip the positive control (not recommended)
#   --help, -h          this help
#
# Always exported: KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_DEBUG=1
# Arms:
#   off    env -u KYVELIX_VIS_FETCH_CSS
#   on     KYVELIX_VIS_FETCH_CSS=1
#   empty  KYVELIX_VIS_FETCH_CSS=      (opt-in; reads as ON)

set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DRIVER="$SCRIPT_DIR/cdp_scrape.mjs"

die() { echo "vis-fetch-report: $*" >&2; exit 2; }

usage() { sed -n '2,45p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0; }

ART=""
BASE_URL=""
PAGES_FILE=""
OUT=""
RUNS=1
EMPTY_ARM=0
TIMEOUT_MS=20000
FETCH_ENV="KYVELIX_VIS_FETCH_CSS"
CONTROL_PAGE="same-origin.html"
NO_CONTROL=0
PAGES=()

while [ $# -gt 0 ]; do
  case "$1" in
    --artifact)    ART="${2:-}"; shift 2 ;;
    --base-url)    BASE_URL="${2:-}"; shift 2 ;;
    --pages-file)  PAGES_FILE="${2:-}"; shift 2 ;;
    --out)         OUT="${2:-}"; shift 2 ;;
    --runs)        RUNS="${2:-}"; shift 2 ;;
    --empty-arm)   EMPTY_ARM=1; shift ;;
    --timeout-ms)  TIMEOUT_MS="${2:-}"; shift 2 ;;
    --fetch-env)   FETCH_ENV="${2:-}"; shift 2 ;;
    --control-page) CONTROL_PAGE="${2:-}"; shift 2 ;;
    --no-control)  NO_CONTROL=1; shift ;;
    --help|-h)     usage ;;
    --*)           die "unknown option: $1 (--help)" ;;
    *)             PAGES+=("$1"); shift ;;
  esac
done

[ -n "$ART" ] || die "--artifact is required"
[ -n "$BASE_URL" ] || die "--base-url is required"
[ -x "$ART/kyvelix" ] || die "no executable engine at $ART/kyvelix"
command -v node >/dev/null 2>&1 || die "node not found (Node >= 21 with global fetch/WebSocket)"
command -v python3 >/dev/null 2>&1 || die "python3 not found"
[ -f "$DRIVER" ] || die "missing CDP driver: $DRIVER"

case "$RUNS" in ''|*[!0-9]*) die "--runs must be a positive integer" ;; esac
[ "$RUNS" -ge 1 ] || die "--runs must be >= 1"

if [ -n "$PAGES_FILE" ]; then
  [ -r "$PAGES_FILE" ] || die "--pages-file not readable: $PAGES_FILE"
  while IFS= read -r line; do
    line="${line%%#*}"
    line="$(printf '%s' "$line" | tr -d '[:space:]')"
    [ -n "$line" ] && PAGES+=("$line")
  done < "$PAGES_FILE"
fi
if [ "${#PAGES[@]}" -eq 0 ]; then PAGES=("/"); fi

if [ -z "$OUT" ]; then OUT="$PWD/vis-fetch-report.$(date -u +%Y%m%dT%H%M%SZ)"; fi
mkdir -p "$OUT" || die "cannot create --out $OUT"
mkdir -p "$OUT/runs" || die "cannot create $OUT/runs"

TSV="$OUT/report.tsv"
MD="$OUT/report.md"
: > "$TSV"

CURRENT_PID=""
cleanup() {
  if [ -n "$CURRENT_PID" ] && kill -0 "$CURRENT_PID" 2>/dev/null; then
    kill "$CURRENT_PID" 2>/dev/null
    for _ in $(seq 1 20); do kill -0 "$CURRENT_PID" 2>/dev/null || break; sleep 0.05; done
    kill -9 "$CURRENT_PID" 2>/dev/null
  fi
}
trap cleanup EXIT INT TERM

free_port() {
  python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

url_for() {
  local page="$1"
  case "$page" in
    http://*|https://*) printf '%s' "$page" ;;
    *) printf '%s/%s' "${BASE_URL%/}" "${page#/}" ;;
  esac
}

# start_engine ARM PORT PREFIX
start_engine() {
  local arm="$1" port="$2" prefix="$3"
  local -a envcmd
  case "$arm" in
    off)   envcmd=(env -u KYVELIX_VIS_FETCH_CSS -u "$FETCH_ENV" KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_DEBUG=1) ;;
    on)    envcmd=(env -u KYVELIX_VIS_FETCH_CSS KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_DEBUG=1 "$FETCH_ENV=1") ;;
    empty) envcmd=(env -u KYVELIX_VIS_FETCH_CSS KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_DEBUG=1 "$FETCH_ENV=") ;;
    *) die "bad arm: $arm" ;;
  esac
  "${envcmd[@]}" "$ART/kyvelix" --remote-debugging-port "$port" --log-level info \
      >"$prefix.engine.out" 2>"$prefix.engine.err" &
  CURRENT_PID=$!
  local i
  for i in $(seq 1 120); do
    if ! kill -0 "$CURRENT_PID" 2>/dev/null; then
      echo "engine exited before CDP was ready (see $prefix.engine.err)" >&2
      return 1
    fi
    if curl -sf -o /dev/null "http://127.0.0.1:$port/json/version" 2>/dev/null; then
      return 0
    fi
    sleep 0.125
  done
  echo "engine CDP did not come up on port $port" >&2
  return 1
}

stop_engine() {
  if [ -n "$CURRENT_PID" ] && kill -0 "$CURRENT_PID" 2>/dev/null; then
    kill "$CURRENT_PID" 2>/dev/null
    for _ in $(seq 1 40); do kill -0 "$CURRENT_PID" 2>/dev/null || break; sleep 0.05; done
    kill -9 "$CURRENT_PID" 2>/dev/null
  fi
  CURRENT_PID=""
}

# parse_row EXTRACT_JSON ENGINE_ERR URL -> prints TSV: text_len tier0 stop source sheets fetch skip
parse_row() {
  python3 - "$1" "$2" "$3" <<'PY'
import json, re, sys

extract_path, err_path, want_url = sys.argv[1], sys.argv[2], sys.argv[3]
NA = "NA"

def dash(v):
    return "-" if v is None or v == "" else str(v)

try:
    with open(extract_path, "r", encoding="utf-8", errors="replace") as fh:
        doc = json.load(fh)
except Exception as exc:  # noqa: BLE001
    print(f"extract-json-error: {exc}", file=sys.stderr)
    print("\t".join([NA] * 7))
    sys.exit(0)

if not doc.get("ok"):
    print(f"extract-not-ok: {doc.get('error', '')}", file=sys.stderr)
    print("\t".join([NA] * 7))
    sys.exit(0)

e = doc.get("extract") or {}
text = e.get("text") or ""
text_len = len(text)  # Python len == Unicode code points, matching Rust chars().count()
tier0 = e.get("frozen_chars")
stop = dash(e.get("stop_reason"))
source = dash(e.get("text_source"))

sheets = NA
fetch = NA
skip = NA
pat = re.compile(r"^\[WKA36\] vis url=(\S+) .*?\bfetched=(\d+)\b.*?\bfetch_ms=([0-9]+(?:\.[0-9]+)?).*?\bskip=(\S+)")
last = None
try:
    with open(err_path, "r", encoding="utf-8", errors="replace") as fh:
        for line in fh:
            m = pat.match(line.strip())
            if m:
                last = m
                if m.group(1) == want_url:
                    break
except OSError:
    pass
if last:
    sheets = last.group(2)
    fetch = last.group(3)
    skip = last.group(4)

print("\t".join([str(text_len), dash(tier0), stop, source, sheets, fetch, skip]))
PY
}


# Positive control: a known-fetching page must fetch >= 1 sheet on the ON arm.
# If it does not, the fetch path (env-var name / flag / engine) is broken and a
# table of all-zero rows would be a false negative, so refuse loudly and print
# no table.
if [ "$NO_CONTROL" -eq 0 ]; then
  ctrl_url="$(url_for "$CONTROL_PAGE")"
  ctrl_code="$(curl -s -o /dev/null -w '%{http_code}' "$ctrl_url" 2>/dev/null || echo 000)"
  if [ "$ctrl_code" != "200" ]; then
    echo "CONTROL FAILED: control page '$CONTROL_PAGE' not served (HTTP $ctrl_code) at $ctrl_url" >&2
    exit 3
  fi
  ctrl_prefix="$OUT/runs/_control.on.1"
  ctrl_port="$(free_port)"
  if ! start_engine on "$ctrl_port" "$ctrl_prefix"; then
    echo "CONTROL FAILED: engine did not start for control page '$CONTROL_PAGE'" >&2
    exit 3
  fi
  node "$DRIVER" "$ctrl_port" "$ctrl_url" "$TIMEOUT_MS" >"$ctrl_prefix.extract.json" 2>"$ctrl_prefix.node.err"
  stop_engine
  ctrl_row="$(parse_row "$ctrl_prefix.extract.json" "$ctrl_prefix.engine.err" "$ctrl_url")"
  ctrl_fetched="$(printf '%s' "$ctrl_row" | cut -f5)"
  case "$ctrl_fetched" in ''|*[!0-9]*) ctrl_fetched=0 ;; esac
  if [ "$ctrl_fetched" -lt 1 ]; then
    echo "CONTROL FAILED: control page '$CONTROL_PAGE' fetched ${ctrl_fetched} sheet(s) on the ON arm (expected >= 1); refusing to report" >&2
    exit 3
  fi
  echo "control OK: '$CONTROL_PAGE' fetched ${ctrl_fetched} sheet(s) on the ON arm"
fi

echo "artifact : $ART/kyvelix"
echo "base url : $BASE_URL"
echo "pages    : ${PAGES[*]}"
echo "runs/arm : $RUNS"
echo "out      : $OUT"
echo

# Header (exact contract columns; `run` appended only when --runs > 1).
if [ "$RUNS" -gt 1 ]; then
  printf 'page\tarm\ttext_len\ttier0_chars\tstop_reason\ttext_source\tsheets_fetched\tfetch_ms\tskip_reason\trun\n' >> "$TSV"
else
  printf 'page\tarm\ttext_len\ttier0_chars\tstop_reason\ttext_source\tsheets_fetched\tfetch_ms\tskip_reason\n' >> "$TSV"
fi

ARMS=(off on)
[ "$EMPTY_ARM" -eq 1 ] && ARMS+=(empty)

for page in "${PAGES[@]}"; do
  url="$(url_for "$page")"
  safe_page="$(printf '%s' "$page" | tr '/?&=:%' '______' | sed 's/^_*//; s/_*$//')"
  [ -n "$safe_page" ] || safe_page="root"
  for arm in "${ARMS[@]}"; do
    for run in $(seq 1 "$RUNS"); do
      prefix="$OUT/runs/${safe_page}.${arm}.${run}"
      port="$(free_port)"
      if ! start_engine "$arm" "$port" "$prefix"; then
        if [ "$RUNS" -gt 1 ]; then
          printf '%s\t%s\tNA\tNA\tNA\tNA\tNA\tNA\tNA\t%s\n' "$page" "$arm" "$run" >> "$TSV"
        else
          printf '%s\t%s\tNA\tNA\tNA\tNA\tNA\tNA\tNA\n' "$page" "$arm" >> "$TSV"
        fi
        stop_engine
        continue
      fi
      node "$DRIVER" "$port" "$url" "$TIMEOUT_MS" >"$prefix.extract.json" 2>"$prefix.node.err"
      stop_engine
      row="$(parse_row "$prefix.extract.json" "$prefix.engine.err" "$url")"
      if [ "$RUNS" -gt 1 ]; then
        printf '%s\t%s\t%s\t%s\n' "$page" "$arm" "$row" "$run" >> "$TSV"
      else
        printf '%s\t%s\t%s\n' "$page" "$arm" "$row" >> "$TSV"
      fi
    done
  done
done

# Render Markdown from the TSV.
python3 - "$TSV" "$MD" <<'PY'
import sys
tsv, md = sys.argv[1], sys.argv[2]
rows = [ln.rstrip("\n").split("\t") for ln in open(tsv, encoding="utf-8") if ln.strip()]
with open(md, "w", encoding="utf-8") as fh:
    if not rows:
        fh.write("(no rows)\n")
        sys.exit(0)
    header = rows[0]
    fh.write("| " + " | ".join(header) + " |\n")
    fh.write("|" + "|".join(["---"] * len(header)) + "|\n")
    for r in rows[1:]:
        r = (r + [""] * len(header))[: len(header)]
        fh.write("| " + " | ".join(r) + " |\n")
PY

echo "--- report ---"
cat "$MD"
echo
echo "wrote: $MD"
echo "wrote: $TSV"
