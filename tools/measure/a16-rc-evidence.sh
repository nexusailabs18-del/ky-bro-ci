#!/usr/bin/env bash
# a16-rc-evidence.sh — A16 evidence bundle: one page, gate ON, operator-visible
# skip reason + the engine's own sheet count.
#
# Produces, for one artifact directory (a release-candidate build):
#   $OUT/scrape.jsonl     the product record (`kyvelix scrape`, one JSON object)
#   $OUT/harness/         vis-fetch-report.sh output (per-run logs + report.tsv)
#   $OUT/evidence.md      the combined evidence table + raw excerpts
#
# The two halves come from the two public surfaces on purpose:
#   * `skip` / `text_len`  -> the operator CLI (`kyvelix scrape --json` on stdout)
#   * `sheets_fetched`, `fetch_ms`, and the same skip -> the engine's own
#     `[WKA36] vis ... skip=` line, captured by the harness
#
# Exit: 0 evidence complete (skip == expected, sheets == 0)
#       1 evidence contradicts the expectation (wrong skip, or sheets != 0)
#       2 usage / environment error
#       3 the product record has no `skip` field (build predates WKA163 emission)
#       5 a run failed
#
# Usage:
#   a16-rc-evidence.sh --artifact DIR --base-url URL [options]
#     --artifact DIR   dir with the shipped `kyvelix` (required)
#     --base-url URL   origin serving the fixture corpus (required)
#     --page PATH      page (default escalating-shell.html)
#     --expect VALUE   expected skip (default tier0-escalate)
#     --out DIR        evidence dir (default ./a16-evidence.<UTC>)
#     --harness PATH   harness (default vis-fetch-report.sh next to this script)

set -u
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ART=""; BASE_URL=""; PAGE="escalating-shell.html"; EXPECT="tier0-escalate"
OUT=""; HARNESS="$SCRIPT_DIR/vis-fetch-report.sh"; PRODUCT_JSON=""

die() { echo "a16: $*" >&2; exit 2; }
while [ $# -gt 0 ]; do
  case "$1" in
    --artifact) ART="${2:-}"; shift 2 ;;
    --base-url) BASE_URL="${2:-}"; shift 2 ;;
    --page)     PAGE="${2:-}"; shift 2 ;;
    --expect)   EXPECT="${2:-}"; shift 2 ;;
    --out)      OUT="${2:-}"; shift 2 ;;
    --harness)  HARNESS="${2:-}"; shift 2 ;;
    --product-json) PRODUCT_JSON="${2:-}"; shift 2 ;;
    --help|-h)  sed -n '2,30p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown argument: $1 (--help)" ;;
  esac
done
[ -n "$ART" ] || die "--artifact DIR is required"
[ -n "$BASE_URL" ] || die "--base-url URL is required"
[ -x "$ART/kyvelix" ] || die "no executable kyvelix in $ART"
[ -f "$HARNESS" ] || die "harness not found: $HARNESS"
[ -n "$OUT" ] || OUT="./a16-evidence.$(date -u +%Y%m%dT%H%M%SZ)"
mkdir -p "$OUT" || die "cannot create $OUT"
URL="${BASE_URL%/}/$PAGE"
COMMIT="$(cat "$ART/source-commit.txt" 2>/dev/null || echo unknown)"

# ---- product surface ------------------------------------------------------
if [ -n "$PRODUCT_JSON" ]; then
  # NOT a build measurement: assert the evidence format on a supplied record.
  [ -f "$PRODUCT_JSON" ] || die "--product-json not found: $PRODUCT_JSON"
  cp "$PRODUCT_JSON" "$OUT/scrape.jsonl"
  RECORD_SRC="supplied: $PRODUCT_JSON (NOT measured from this artifact)"
else
  PORT=$(( 20000 + RANDOM % 2000 ))
  env KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_FETCH_CSS=1 \
    "$ART/kyvelix" scrape --engine "$ART/kyvelix" --port-base "$PORT" --retries 0 \
    --timeout-ms 30000 "$URL" > "$OUT/scrape.jsonl" 2> "$OUT/scrape.err"
  [ $? = 0 ] && [ -s "$OUT/scrape.jsonl" ] || { echo "a16: scrape failed"; tail -5 "$OUT/scrape.err"; exit 5; }
  RECORD_SRC="kyvelix scrape (this artifact)"
fi

PRODUCT="$(python3 - "$OUT/scrape.jsonl" <<'PY'
import json, sys
rec = json.loads(next(l for l in open(sys.argv[1]) if l.strip()))
print(json.dumps({
  "skip": rec.get("skip", "ABSENT"),
  "text_len": rec.get("text_len"),
  "status": rec.get("status"),
  "engine": rec.get("engine"),
  "keys": sorted(rec),
}))
PY
)"

# ---- engine surface (sheet count) -----------------------------------------
bash "$HARNESS" --artifact "$ART" --base-url "$BASE_URL" --out "$OUT/harness" --runs 1 "$PAGE" \
  > "$OUT/harness.out" 2>&1 || { echo "a16: harness failed"; tail -8 "$OUT/harness.out"; exit 5; }
TSV="$OUT/harness/report.tsv"
VIS="$(grep -h 'WKA36] vis' "$OUT"/harness/runs/"$PAGE".on.1.engine.err 2>/dev/null | tail -1)"
SHEETS="$(printf '%s' "$VIS" | grep -o 'fetched=[0-9]*' | cut -d= -f2)"
FETCH_MS="$(printf '%s' "$VIS" | grep -o 'fetch_ms=[0-9.]*' | cut -d= -f2)"
ENGINE_SKIP="$(printf '%s' "$VIS" | grep -o 'skip=[^ ]*' | cut -d= -f2)"
HARNESS_SKIP="$(python3 - "$TSV" "$PAGE" <<'PY'
import sys
rows=[l.rstrip("\n").split("\t") for l in open(sys.argv[1]) if l.strip()]
hdr=rows[0]; i=hdr.index("skip_reason") if "skip_reason" in hdr else None
for r in rows[1:]:
    if i is not None and r[0]==sys.argv[2] and r[1]=="on":
        print(r[i]); break
else:
    print("<NONE>")
PY
)"

# ---- report ---------------------------------------------------------------
SKIP="$(python3 -c 'import json,sys;print(json.loads(sys.argv[1])["skip"])' "$PRODUCT")"
{
  echo "# A16 evidence — $PAGE, gate ON"
  echo
  echo "artifact : $ART"
  echo "commit   : $COMMIT"
  echo "url      : $URL"
  echo "env      : KYVELIX_EXTRACTION_MODE=1 KYVELIX_VIS_FETCH_CSS=1"
  echo "record   : $RECORD_SRC"
  echo
  echo "| surface | field | value |"
  echo "|---|---|---|"
  echo "| product (\`kyvelix scrape\`) | \`skip\` | \`$SKIP\` |"
  echo "| product | \`text_len\` | $(python3 -c 'import json,sys;print(json.loads(sys.argv[1])["text_len"])' "$PRODUCT") |"
  echo "| engine (\`[WKA36] vis\`) | \`skip\` | \`$ENGINE_SKIP\` |"
  echo "| engine | \`fetched\` | **$SHEETS** |"
  echo "| engine | \`fetch_ms\` | $FETCH_MS |"
  echo "| harness | \`skip_reason\` | \`$HARNESS_SKIP\` |"
  echo
  echo '```'
  echo "product record: $(head -1 "$OUT/scrape.jsonl" | cut -c1-400)"
  echo "engine vis    : $VIS"
  echo '```'
} > "$OUT/evidence.md"

cat "$OUT/evidence.md"
echo
if [ "$SKIP" = "ABSENT" ]; then
  echo "RESULT: product record has NO 'skip' field (build predates WKA163 emission) — evidence incomplete" >&2
  exit 3
fi
[ "$SKIP" = "$EXPECT" ] && [ "$SHEETS" = "0" ] && { echo "RESULT: skip=$EXPECT with 0 sheets fetched — A16 evidence complete"; exit 0; }
echo "RESULT: expected skip=$EXPECT with 0 sheets, got skip=$SKIP sheets=$SHEETS" >&2
exit 1
