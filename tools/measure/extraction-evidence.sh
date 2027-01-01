#!/usr/bin/env bash
# extraction-evidence.sh — the reproducible evidence pack for the KYVELIX
# text-scraping product.
#
# Scope (binding): ONE engine, text scraping only. Media (images, video
# decode, canvas/WebGL, fonts, audio) and rendering are separate tasks; this
# pack measures neither, and their absence here is not a defect. Extraction
# mode is a runtime mode of the same binary (KYVELIX_EXTRACTION_MODE=1), not a
# second product.
#
# What it does, in order:
#   1. verifies the pinned sha256 of the shipped `kyvelix` and `kyvelix-scrape`
#      binaries (and the source commit) — a mismatch prints EVIDENCE FAILED and
#      exits 4 before anything is measured;
#   2. starts the offline fixture corpus (tools/vis-fixtures/serve.py) on two
#      free ports, so the same-origin and cross-origin shapes both work;
#   3. runs each page with a fresh engine on both arms
#        off = env -u KYVELIX_VIS_FETCH_CSS
#        on  = KYVELIX_VIS_FETCH_CSS=1
#      driving the engine over CDP with tools/measure/cdp_scrape.mjs;
#   4. prints one table: page | arm | skip | requests | backend | text_len | pruned.
#
# Column sources (all measured, none inferred):
#   skip      the `skip=` field of the engine's own `[WKA36] vis url=<page> ...`
#             stderr line; `none` when the engine logged no such line
#   requests  HTTP requests the fixture server logged during that run's window
#             (page + every stylesheet it asked for), counted from its access log
#   backend   `native` when the Kyvelix.extract reply says has_scripts=false
#             (the Rust arena answered, no page JS ran), `js-dom` when true,
#             `extract-failed` when the reply was not ok
#   text_len  code points in the reply's `text` field
#   pruned    `pruned=` from the same [WKA36] line (nodes the visibility plan
#             removed from the extraction DOM)
#
# Nothing here builds Rust: it runs shipped binaries plus python3, node and curl.
#
# Usage: extraction-evidence.sh [--artifact DIR] [--out DIR] [--delay-ms N] [--help]

set -uo pipefail

KYVELIX_SHA256="89fe1fc39291ec91cd12645923d47dff129723d51ffd1c68e73e7d4423a86924"
KYVELIX_SCRAPE_SHA256="8846394276671bb562d8c1dd1b4761927114355c72e274234c466ec6e13e3afa"
SOURCE_COMMIT="fdf46541921d00fc64d4addda81a1e8114da3ddb"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"
SERVE="$REPO_DIR/tools/vis-fixtures/serve.py"
FIXTURES="$REPO_DIR/tools/vis-fixtures"
DRIVER="$SCRIPT_DIR/cdp_scrape.mjs"

ART="/workspace/subagents/artifact-pin5"
OUT=""
DELAY_MS=200
PAGES=(same-origin.html tier0-heavy.html escalating-shell.html cross-origin.html over-cap.html)

die() { echo "extraction-evidence: $*" >&2; exit 2; }
usage() { sed -n '2,46p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0; }

while [ $# -gt 0 ]; do
  case "$1" in
    --artifact) ART="${2:-}"; shift 2 ;;
    --out)      OUT="${2:-}"; shift 2 ;;
    --delay-ms) DELAY_MS="${2:-}"; shift 2 ;;
    -h|--help)  usage ;;
    *) die "unknown argument: $1 (--help)" ;;
  esac
done

for f in "$SERVE" "$DRIVER"; do [ -f "$f" ] || die "missing $f"; done
for t in python3 node curl sha256sum; do command -v "$t" >/dev/null 2>&1 || die "$t not found"; done

# ---- 1. artifact identity: fail loudly, before measuring anything -----------
[ -x "$ART/kyvelix" ] || die "no executable engine at $ART/kyvelix"
[ -x "$ART/kyvelix-scrape" ] || die "no executable scrape front end at $ART/kyvelix-scrape"
fail=0
check_sha() {
  local file="$1" want="$2" got
  got="$(sha256sum "$file" | awk '{print $1}')"
  if [ "$got" != "$want" ]; then
    echo "EVIDENCE FAILED: sha256 mismatch for $file" >&2
    echo "  expected $want" >&2
    echo "  got      $got" >&2
    fail=1
  else
    echo "sha256 OK  $(basename "$file")  $got"
  fi
}
check_sha "$ART/kyvelix" "$KYVELIX_SHA256"
check_sha "$ART/kyvelix-scrape" "$KYVELIX_SCRAPE_SHA256"
if [ -f "$ART/source-commit.txt" ]; then
  got_commit="$(tr -d '[:space:]' < "$ART/source-commit.txt")"
  if [ "$got_commit" != "$SOURCE_COMMIT" ]; then
    echo "EVIDENCE FAILED: source commit mismatch (expected $SOURCE_COMMIT, got $got_commit)" >&2
    fail=1
  else
    echo "source     $got_commit"
  fi
fi
[ "$fail" -eq 0 ] || { echo "EVIDENCE FAILED: artifact does not match the pinned build; no table printed." >&2; exit 4; }

# ---- 2. fixture corpus on two ports ----------------------------------------
free_port() {
  python3 - <<'PY'
import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()
PY
}
PRIMARY_PORT="$(free_port)"
ALT_PORT="$(free_port)"
[ "$ALT_PORT" != "$PRIMARY_PORT" ] || ALT_PORT="$(free_port)"

if [ -z "$OUT" ]; then OUT="$PWD/extraction-evidence.$(date -u +%Y%m%dT%H%M%SZ)"; fi
mkdir -p "$OUT" || die "cannot create --out $OUT"
SERVE_LOG="$OUT/serve.log"
ENGINE_PID=""
SERVE_PID=""

cleanup() {
  for pid in "$ENGINE_PID" "$SERVE_PID"; do
    [ -n "$pid" ] || continue
    kill -0 "$pid" 2>/dev/null || continue
    kill "$pid" 2>/dev/null
    for _ in $(seq 1 40); do kill -0 "$pid" 2>/dev/null || break; sleep 0.05; done
    kill -9 "$pid" 2>/dev/null
  done
}
trap cleanup EXIT INT TERM

python3 "$SERVE" --dir "$FIXTURES" --primary-port "$PRIMARY_PORT" --alt-port "$ALT_PORT" \
    --sheet-delay-ms "$DELAY_MS" >"$OUT/serve.out" 2>"$SERVE_LOG" &
SERVE_PID=$!
BASE_URL="http://127.0.0.1:$PRIMARY_PORT"
for _ in $(seq 1 100); do
  [ "$(curl -s -o /dev/null -w '%{http_code}' "$BASE_URL/same-origin.html" 2>/dev/null)" = "200" ] && break
  sleep 0.1
done
[ "$(curl -s -o /dev/null -w '%{http_code}' "$BASE_URL/same-origin.html" 2>/dev/null)" = "200" ] \
  || die "fixture server did not come up on $BASE_URL"

echo "artifact   $ART"
echo "fixtures   $BASE_URL (alt $ALT_PORT, sheet delay ${DELAY_MS} ms)"
echo

# ---- 3. run every page on both arms ---------------------------------------
ROWS="$OUT/rows.tsv"
: > "$ROWS"
FAILED=0

start_engine() {
  local arm="$1" port="$2" prefix="$3"
  local -a envcmd
  case "$arm" in
    off) envcmd=(env -u KYVELIX_VIS_FETCH_CSS KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_DEBUG=1) ;;
    on)  envcmd=(env -u KYVELIX_VIS_FETCH_CSS KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_DEBUG=1 KYVELIX_VIS_FETCH_CSS=1) ;;
    *) die "bad arm: $arm" ;;
  esac
  "${envcmd[@]}" "$ART/kyvelix" --remote-debugging-port "$port" --log-level info \
      >"$prefix.engine.out" 2>"$prefix.engine.err" &
  ENGINE_PID=$!
  for _ in $(seq 1 120); do
    kill -0 "$ENGINE_PID" 2>/dev/null || return 1
    curl -sf -o /dev/null "http://127.0.0.1:$port/json/version" 2>/dev/null && return 0
    sleep 0.125
  done
  return 1
}

stop_engine() {
  [ -n "$ENGINE_PID" ] || return 0
  kill "$ENGINE_PID" 2>/dev/null
  for _ in $(seq 1 40); do kill -0 "$ENGINE_PID" 2>/dev/null || break; sleep 0.05; done
  kill -9 "$ENGINE_PID" 2>/dev/null
  ENGINE_PID=""
}

for page in "${PAGES[@]}"; do
  for arm in off on; do
    tag="$OUT/$(printf '%s.%s' "${page%.html}" "$arm")"
    port="$(free_port)"
    if ! start_engine "$arm" "$port" "$tag"; then
      echo "engine failed to start: $page/$arm (see $tag.engine.err)" >&2
      printf '%s\t%s\tengine-failed\t-\t-\t-\t-\n' "$page" "$arm" >> "$ROWS"
      FAILED=1
      continue
    fi
    before="$(wc -l < "$SERVE_LOG")"
    node "$DRIVER" "$port" "$BASE_URL/$page" 20000 >"$tag.extract.json" 2>"$tag.driver.err"
    after="$(wc -l < "$SERVE_LOG")"
    stop_engine
    reqs=$((after - before))
    python3 - "$page" "$arm" "$reqs" "$tag.extract.json" "$tag.engine.err" "$BASE_URL/$page" >> "$ROWS" <<'PY'
import json, re, sys

page, arm, reqs, extract_path, err_path, want_url = sys.argv[1:7]
NA = "-"

def row(skip, backend, text_len, pruned):
    print("\t".join([page, arm, skip, reqs, backend, str(text_len), pruned]))

try:
    doc = json.load(open(extract_path, encoding="utf-8", errors="replace"))
except Exception:
    row(NA, "extract-failed", NA, NA); raise SystemExit(0)

e = doc.get("extract") or {}
if not doc.get("ok") or not e:
    row(NA, "extract-failed", NA, NA); raise SystemExit(0)

backend = "js-dom" if e.get("has_scripts") else "native"
text_len = len(e.get("text") or "")

# The [WKA36] vis line is `key=value` throughout; parse it rather than matching
# a fixed field order (skip= comes after pruned=).
fields = {}
for line in open(err_path, encoding="utf-8", errors="replace"):
    line = line.strip()
    m = re.match(r"^\[WKA36\] vis url=(\S+) (.*)$", line)
    if not m:
        continue
    fields = dict(re.findall(r"(\w+)=([^\s]+)", m.group(2)))
    if m.group(1) == want_url:
        break

row(fields.get("skip", NA), backend, text_len, fields.get("pruned", NA))
PY
    tail -1 "$ROWS" | awk -F'\t' '{printf "run %-18s %-3s skip=%-20s req=%s backend=%s len=%s\n", $1, $2, $3, $4, $5, $6}' >&2
  done
done

# ---- 4. one table ---------------------------------------------------------
echo
echo "| page | arm | skip | requests | backend | text_len | pruned |"
echo "|---|---|---|---|---|---|---|"
awk -F'\t' '{printf "| %s | %s | %s | %s | %s | %s | %s |\n", $1, $2, $3, $4, $5, $6, $7}' "$ROWS"

echo
echo "TSV: $ROWS"
echo "scope: text scraping only — no media decode, no rendering; those are separate tasks."
if [ "$FAILED" -ne 0 ] || grep -q 'extract-failed\|engine-failed' "$ROWS"; then
  echo "EVIDENCE FAILED: at least one run produced no extract reply." >&2
  exit 5
fi
exit 0
