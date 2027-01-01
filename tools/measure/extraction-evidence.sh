#!/usr/bin/env bash
# D7 extraction evidence pack — one command, one table.
#
#   tools/measure/extraction-evidence.sh [--artifact DIR] [--repo DIR] [--timeout-ms N]
#
# What it does, in order:
#   1. verifies the shipped artifact's sha256 (kyvelix, kyvelix-scrape) and
#      aborts with exit 3 if either binary is not the pinned build;
#   2. starts tools/vis-fixtures/serve.py on two probed ports;
#   3. drives the engine in extraction mode (KYVELIX_EXTRACTION_MODE=1,
#      KYVELIX_VIS_FETCH_CSS=1) at each page over CDP (tools/measure/cdp_scrape.mjs);
#   4. prints one table: backend, skip reason, HTTP requests the engine made,
#      sheet bytes, fetch ms, extracted text length.
#
# Scope: text scraping only. No page is rendered, painted or decoded; media is a
# separate task and its absence here is not a defect.
#
# Needs: bash, python3, node >= 21 (same as tools/measure/vis-fetch-report.sh).
# It never builds anything: both binaries come from the artifact directory.
set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../.." && pwd)"
ARTIFACT="/workspace/subagents/artifact-pin5"
TIMEOUT_MS=20000

# Pinned build: source commit fdf46541 (artifact-pin5).
EXPECT_KYVELIX="89fe1fc39291ec91cd12645923d47dff129723d51ffd1c68e73e7d4423a86924"
EXPECT_SCRAPE="8846394276671bb562d8c1dd1b4761927114355c72e274234c466ec6e13e3afa"

PAGES=(same-origin.html tier0-hides.html hidden-mechs.html tier0-heavy.html over-cap.html cross-origin.html escalating-shell.html)

die() { printf 'extraction-evidence: FATAL: %s\n' "$*" >&2; exit 3; }

while [ $# -gt 0 ]; do
  case "$1" in
    --artifact) ARTIFACT="${2:?--artifact needs a directory}"; shift 2 ;;
    --repo) REPO="${2:?--repo needs a directory}"; shift 2 ;;
    --timeout-ms) TIMEOUT_MS="${2:?--timeout-ms needs a value}"; shift 2 ;;
    -h|--help) sed -n '2,20p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

ENGINE="$ARTIFACT/kyvelix"
SCRAPE="$ARTIFACT/kyvelix-scrape"
SERVER="$REPO/tools/vis-fixtures/serve.py"
DRIVER="$SCRIPT_DIR/cdp_scrape.mjs"
[ -f "$ENGINE" ] || die "engine not found: $ENGINE"
[ -f "$SCRAPE" ] || die "scrape binary not found: $SCRAPE"
[ -f "$SERVER" ] || die "fixture server not found: $SERVER"
[ -f "$DRIVER" ] || die "CDP driver not found: $DRIVER"
command -v node >/dev/null 2>&1 || die "node not found (Node >= 21 with global fetch/WebSocket)"
command -v python3 >/dev/null 2>&1 || die "python3 not found"
command -v sha256sum >/dev/null 2>&1 || die "sha256sum not found"
for page in "${PAGES[@]}"; do
  [ -f "$REPO/tools/vis-fixtures/$page" ] || die "fixture page missing: tools/vis-fixtures/$page"
done

# ---- 1. artifact identity -------------------------------------------------
got_engine="$(sha256sum "$ENGINE" | cut -d' ' -f1)"
got_scrape="$(sha256sum "$SCRAPE" | cut -d' ' -f1)"
if [ "$got_engine" != "$EXPECT_KYVELIX" ]; then
  printf 'extraction-evidence: FATAL: ARTIFACT HASH MISMATCH\n  kyvelix\n    expected %s\n    actual   %s\n' \
    "$EXPECT_KYVELIX" "$got_engine" >&2
  exit 3
fi
if [ "$got_scrape" != "$EXPECT_SCRAPE" ]; then
  printf 'extraction-evidence: FATAL: ARTIFACT HASH MISMATCH\n  kyvelix-scrape\n    expected %s\n    actual   %s\n' \
    "$EXPECT_SCRAPE" "$got_scrape" >&2
  exit 3
fi
printf 'artifact OK  %s  (kyvelix %s…, kyvelix-scrape %s…, commit %s)\n' \
  "$ARTIFACT" "${got_engine:0:8}" "${got_scrape:0:8}" \
  "$(cat "$ARTIFACT/source-commit.txt" 2>/dev/null | cut -c1-8)"

# ---- 2. fixture server on probed ports -----------------------------------
free_port() { python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()'; }
P1="$(free_port)"; P2="$(free_port)"
TMP="$(mktemp -d)"
SRV_LOG="$TMP/server.log"
SRV_PID=""
cleanup() { [ -n "$SRV_PID" ] && kill "$SRV_PID" 2>/dev/null; }
trap cleanup EXIT
python3 "$SERVER" --dir "$REPO/tools/vis-fixtures" --primary-port "$P1" --alt-port "$P2" >"$SRV_LOG" 2>&1 &
SRV_PID=$!
for _ in $(seq 1 100); do
  curl -sf -o /dev/null "http://127.0.0.1:$P1/same-origin.html" && break
  sleep 0.1
done
curl -sf -o /dev/null "http://127.0.0.1:$P1/same-origin.html" || die "fixture server did not answer on port $P1"
printf 'fixture server http://127.0.0.1:%s (alt %s), log %s\n\n' "$P1" "$P2" "$SRV_LOG"

# ---- 3. run every page in extraction mode --------------------------------
printf '%-22s %-20s %-18s %-8s %-46s %6s %8s %8s\n' \
  page backend skip requests paths bytes fetch_ms text_len
fail=0
media_total=0
for page in "${PAGES[@]}"; do
  url="http://127.0.0.1:$P1/$page"
  Q="$(free_port)"
  eng_log="$TMP/$page.engine.log"
  before=$(wc -l <"$SRV_LOG")
  env KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_FETCH_CSS=1 KYVELIX_VIS_DEBUG=1 \
    "$ENGINE" --remote-debugging-port="$Q" >"$eng_log" 2>&1 &
  eng_pid=$!
  ready=0
  for _ in $(seq 1 150); do
    if curl -sf -o /dev/null "http://127.0.0.1:$Q/json/version"; then ready=1; break; fi
    sleep 0.1
  done
  [ "$ready" = 1 ] || { kill "$eng_pid" 2>/dev/null; die "engine did not open CDP port $Q for $page"; }
  node "$DRIVER" "$Q" "$url" "$TIMEOUT_MS" >"$TMP/$page.extract.json" 2>"$TMP/$page.node.err"
  kill "$eng_pid" 2>/dev/null; wait "$eng_pid" 2>/dev/null
  after=$(wc -l <"$SRV_LOG")

  paths="$(sed -n "$((before + 1)),${after}p" "$SRV_LOG" | grep -o 'GET /[^ ]*' | sed 's/GET //' | paste -sd, -)"
  nreq=$(printf '%s' "$paths" | tr ',' '\n' | grep -c . )
  nmedia=$(printf '%s' "$paths" | tr ',' '\n' | grep -icE '\.(png|jpe?g|gif|webp|avif|bmp|svg|ico|mp4|m4v|webm|mov|mp3|m4a|ogg|wav|woff2?|ttf|otf|eot)$')
  media_total=$((media_total + nmedia))
  skip="$(grep -o '\[WKA36\] vis url=[^ ]* .*skip=[^ ]*' "$eng_log" | head -1 | sed 's/.*skip=//')"
  [ -n "$skip" ] || skip="NO-VIS-LINE"
  bytes="$(grep -o '\[WKA36\] vis url=[^ ]* .*skip=[^ ]*' "$eng_log" | head -1 | sed -n 's/.* bytes=\([0-9]*\).*/\1/p')"
  fms="$(grep -o '\[WKA36\] vis url=[^ ]* .*skip=[^ ]*' "$eng_log" | head -1 | sed -n 's/.* fetch_ms=\([0-9.]*\).*/\1/p')"
  backend="$(grep -o 'JS engine selected: [a-z0-9]* (reason: [^)]*)' "$eng_log" | head -1 | sed 's/JS engine selected: //')"
  [ -n "$backend" ] || backend="?"
  tlen="$(python3 - "$TMP/$page.extract.json" <<'PY'
import json, sys
try:
    d = json.load(open(sys.argv[1]))
    x = d.get("extract") or d
    print(len(x.get("text") or ""))
except Exception:
    print("-")
PY
)"
  [ "$tlen" = "-" ] && fail=1
  backend_short="$(printf '%s' "$backend" | sed 's/ (reason: /:/; s/)$//')"
  printf '%-22s %-20s %-18s %-8s %-46s %6s %8s %8s\n' \
    "$page" "$backend_short" "$skip" "$nreq" "${paths:--}" "${bytes:--}" "${fms:--}" "$tlen"
done

echo
printf 'media requests (image/video/audio/font by extension) across all pages: %s (expected 0)\n' "$media_total"
printf 'scope: text scraping only — no paint, raster, video decode, canvas/WebGL, font or audio work.\n'
printf 'media/rendering are separate tasks; their absence here is the expected result, not a defect.\n'
printf 'note: the pinned artifact is its own build; its skip-reason strings and gate behaviour are not\n'
printf '      necessarily the current source tree (see %s/source-commit.txt).\n' "$ARTIFACT"
[ "$fail" = 0 ] || die "one or more pages produced no extract payload"
