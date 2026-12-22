#!/usr/bin/env bash
# KYVELIX-AGENTA-CHROMEREF: run the whole Chrome-reference capture matrix.
#
# Captures, from real Chrome-for-Testing 131 and from the KYVELIX engine:
#   M4  Network.requestWillBeSent event stream  (diff.js)
#   M5  HTTP/2 connection fingerprint           (diff-h2.js)
#   M6  CreepJS-style fingerprint surface       (diff-fingerprint.js)
#   M9  Selenium reference smoke + gap analysis (selenium-smoke.js)
#
# Usage:
#   scripts/capture-chrome-reference.sh [--kyvelix-cdp ws://127.0.0.1:9333/devtools/browser/ID]
#
# If --kyvelix-cdp is omitted, an already-running KYVELIX on port 9333 is
# auto-discovered from /json/version.
#
# Requires: node, openssl (for the TLS cert), Chrome-for-Testing at
# $KYVELIX_CHROME_BIN (default /mnt/temp/chrome-for-testing/chrome-linux64/chrome).

set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CR="$ROOT/tests/chrome-reference"
FIXTURE_PORT=9500
TLS_PORT=9501
KYVELIX_PORT="${KYVELIX_CDP_PORT:-9333}"

KYVELIX_CDP=""
while [ $# -gt 0 ]; do
  case "$1" in
    --kyvelix-cdp) KYVELIX_CDP="$2"; shift 2 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done

log() { printf '\n=== %s ===\n' "$1"; }

# --- TLS cert (self-signed, permanent) ---
if [ ! -f "$CR/fixtures/tls/cert.pem" ]; then
  log "generating self-signed TLS cert"
  mkdir -p "$CR/fixtures/tls"
  openssl req -x509 -newkey rsa:2048 \
    -keyout "$CR/fixtures/tls/key.pem" -out "$CR/fixtures/tls/cert.pem" \
    -days 3650 -nodes -subj "/CN=127.0.0.1" \
    -addext "subjectAltName=IP:127.0.0.1,DNS:localhost" >/dev/null 2>&1
fi

# --- fixture servers ---
log "starting fixture servers"
node "$CR/fixture-server.js" --port "$FIXTURE_PORT" >/tmp/kyref-fixture.log 2>&1 &
FIXTURE_PID=$!
node "$CR/https-fixture-server.js" --port "$TLS_PORT" >/tmp/kyref-tls.log 2>&1 &
TLS_PID=$!
trap 'kill $FIXTURE_PID $TLS_PID 2>/dev/null' EXIT
sleep 1.5
curl -s -o /dev/null -w "fixture http://127.0.0.1:$FIXTURE_PORT -> %{http_code}\n" "http://127.0.0.1:$FIXTURE_PORT/chrome-ref/simple.html"
curl -sk -o /dev/null -w "fixture https://127.0.0.1:$TLS_PORT -> %{http_code}\n" "https://127.0.0.1:$TLS_PORT/chrome-ref/h2-probe.html"

# --- discover KYVELIX CDP ---
if [ -z "$KYVELIX_CDP" ]; then
  KYVELIX_CDP="$(curl -s "http://127.0.0.1:$KYVELIX_PORT/json/version" | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>{try{console.log(JSON.parse(s).webSocketDebuggerUrl)}catch(e){console.log("")}})')"
fi
if [ -z "$KYVELIX_CDP" ]; then
  echo "WARNING: no KYVELIX CDP endpoint found on port $KYVELIX_PORT — ours-side captures will be skipped" >&2
fi

# --- M4 ---
log "M4: Network.requestWillBeSent matrix"
node "$CR/capture.js" --engine chrome --out "$CR/chrome/matrix.json"
if [ -n "$KYVELIX_CDP" ]; then
  node "$CR/capture.js" --engine kyvelix --cdp "$KYVELIX_CDP" --out "$CR/ours/matrix.json"
  node "$CR/diff.js" --chrome "$CR/chrome/matrix.json" --ours "$CR/ours/matrix.json" \
    --out-json "$CR/reports/m4-diff.json" --out-md "$CR/reports/m4-requestwillbesent-diff.md"
else
  echo "skipped ours capture (no KYVELIX)"
fi

# --- M5 ---
log "M5: HTTP/2 fingerprint"
node "$CR/capture-h2.js" --engine chrome --out "$CR/chrome/h2.json"
node "$CR/capture-h2.js" --engine kyvelix --out "$CR/ours/h2.json"
node "$CR/diff-h2.js" --chrome "$CR/chrome/h2.json" --ours "$CR/ours/h2.json" \
  --out-json "$CR/reports/m5-h2-diff.json" --out-md "$CR/reports/m5-h2-fingerprint.md"

# --- M6 ---
log "M6: fingerprint baseline"
node "$CR/probe-fingerprint.js" --engine chrome --out "$CR/chrome/fingerprint.json"
if [ -n "$KYVELIX_CDP" ]; then
  node "$CR/probe-fingerprint.js" --engine kyvelix --cdp "$KYVELIX_CDP" --out "$CR/ours/fingerprint.json"
  node "$CR/diff-fingerprint.js" --chrome "$CR/chrome/fingerprint.json" --ours "$CR/ours/fingerprint.json" \
    --out-json "$CR/reports/m6-fingerprint-diff.json" --out-md "$CR/reports/m6-fingerprint-diff.md"
else
  echo "skipped ours capture (no KYVELIX)"
fi

# --- M9 ---
log "M9: Selenium smoke + gap analysis"
node "$CR/selenium-smoke.js"

log "done — reports in $CR/reports/"
ls -1 "$CR/reports/"
