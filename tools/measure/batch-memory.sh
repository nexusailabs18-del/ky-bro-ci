#!/usr/bin/env bash
# W4 batch memory peak — black-box, one engine, text scraping only.
#
#   tools/measure/batch-memory.sh [--artifact DIR] [--corpus FILE] [--batches "1 5 13"]
#                                 [--repeats N] [--concurrency N] [--timeout-ms N]
#                                 [--out-dir DIR]
#
# What it does, in order:
#   1. verifies the shipped artifact's sha256 and prints the pinned commit;
#   2. loads the corpus (JSONL with a "url" key, or one URL per line);
#   3. for each batch size N runs ONE `kyvelix scrape` invocation over the first
#      N corpus URLs (nested batches: 1 ⊂ 5 ⊂ 13), concurrency pinned;
#   4. repeats each batch --repeats times (default 3) and reports the median
#      parent peak RSS per batch (kernel high-water mark via
#      tools/measure/peak-rss.py) with the observed min–max, wall time and the
#      number of pages that answered.
#
# Scope: the parent process only. Each URL is scraped by its own child engine
# (docs/scrape-cli.md), so this measures the scheduler's memory, not per-page
# cost — per-site PSS is WKA98 §4. Nothing here changes the engine's memory
# management or profiles allocations. A zero-URL batch is not expressible:
# `kyvelix scrape` exits 2 with "no URLs given", so batch 1 is the baseline.
#
# Needs: bash, python3, sha256sum. No cargo, no builds, no Node.
set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$SCRIPT_DIR/../.." && pwd)"
ARTIFACT="/workspace/subagents/artifact-pin5"
CORPUS="/workspace/subagents/lanes/L2/fixtures/gate-reach/corpus-13-verdicts.jsonl"
BATCHES="1 5 13"
REPEATS=3
CONCURRENCY=1
TIMEOUT_MS=30000
OUT_DIR="/tmp/b16-batch-memory"

# Pinned build: source commit fdf46541 (artifact-pin5).
EXPECT_KYVELIX="89fe1fc39291ec91cd12645923d47dff129723d51ffd1c68e73e7d4423a86924"
EXPECT_SCRAPE="8846394276671bb562d8c1dd1b4761927114355c72e274234c466ec6e13e3afa"

die() { printf 'batch-memory: FATAL: %s\n' "$*" >&2; exit 3; }

while [ $# -gt 0 ]; do
  case "$1" in
    --artifact) ARTIFACT="${2:?--artifact needs a directory}"; shift 2 ;;
    --corpus) CORPUS="${2:?--corpus needs a file}"; shift 2 ;;
    --batches) BATCHES="${2:?--batches needs sizes}"; shift 2 ;;
    --repeats) REPEATS="${2:?--repeats needs a count}"; shift 2 ;;
    --concurrency) CONCURRENCY="${2:?--concurrency needs a value}"; shift 2 ;;
    --timeout-ms) TIMEOUT_MS="${2:?--timeout-ms needs a value}"; shift 2 ;;
    --out-dir) OUT_DIR="${2:?--out-dir needs a directory}"; shift 2 ;;
    -h|--help) sed -n '2,23p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) die "unknown argument: $1" ;;
  esac
done

ENGINE="$ARTIFACT/kyvelix"
HELPER="$SCRIPT_DIR/peak-rss.py"
[ -f "$ENGINE" ] || die "engine not found: $ENGINE"
[ -f "$HELPER" ] || die "helper not found: $HELPER"
[ -f "$CORPUS" ] || die "corpus not found: $CORPUS (pass --corpus FILE)"
command -v python3 >/dev/null 2>&1 || die "python3 not found"
command -v sha256sum >/dev/null 2>&1 || die "sha256sum not found"

# ---- 1. artifact identity -------------------------------------------------
got="$(sha256sum "$ENGINE" | cut -d' ' -f1)"
[ "$got" = "$EXPECT_KYVELIX" ] || die "ARTIFACT HASH MISMATCH: kyvelix expected $EXPECT_KYVELIX, got $got"
if [ -f "$ARTIFACT/kyvelix-scrape" ]; then
  got2="$(sha256sum "$ARTIFACT/kyvelix-scrape" | cut -d' ' -f1)"
  [ "$got2" = "$EXPECT_SCRAPE" ] || die "ARTIFACT HASH MISMATCH: kyvelix-scrape expected $EXPECT_SCRAPE, got $got2"
fi
COMMIT="$(cut -c1-40 "$ARTIFACT/source-commit.txt" 2>/dev/null)"
printf 'artifact OK  %s  (kyvelix %s…, commit %s)\n' "$ARTIFACT" "${got:0:8}" "${COMMIT:0:8}"

# ---- 2. corpus ------------------------------------------------------------
mapfile -t URLS < <(python3 - "$CORPUS" <<'PY'
import json, sys
for line in open(sys.argv[1], encoding="utf-8"):
    line = line.strip()
    if not line or line.startswith("#"):
        continue
    if line.startswith("{"):
        url = json.loads(line).get("url")
        if url:
            print(url)
    else:
        print(line)
PY
)
[ "${#URLS[@]}" -gt 0 ] || die "corpus has no URLs: $CORPUS"
printf 'corpus       %s  (%d URLs)\n' "$CORPUS" "${#URLS[@]}"
for n in $BATCHES; do
  [ "$n" -le "${#URLS[@]}" ] || die "batch size $n exceeds corpus (${#URLS[@]} URLs)"
done

mkdir -p "$OUT_DIR" || die "cannot create $OUT_DIR"

# ---- 3. run one batch -----------------------------------------------------
# Sets PEAK_KB WALL_S PAGES_OK RC OUT_FILE
run_batch() {
  local n="$1" run="$2" tag="batch-$1-run$2" i
  OUT_FILE="$OUT_DIR/$tag.jsonl"
  local meta_file="$OUT_DIR/$tag.meta.json"
  local -a args=(--concurrency "$CONCURRENCY" --per-host 1 --retries 0
                 --timeout-ms "$TIMEOUT_MS")
  for ((i = 0; i < n; i++)); do args+=("${URLS[$i]}"); done
  python3 "$HELPER" --meta "$meta_file" -- \
    env KYVELIX_EXTRACTION_MODE=1 "$ENGINE" scrape "${args[@]}" \
    > "$OUT_FILE" 2> "$OUT_DIR/$tag.err"
  [ -s "$meta_file" ] || die "no measurement for $tag (see $OUT_DIR/$tag.err)"
  read -r RC PEAK_KB CHILD_KB WALL_S < <(python3 -c '
import json, sys
m = json.load(open(sys.argv[1]))
print(m["rc"], m["parent_peak_rss_kb"], m["child_peak_rss_kb"], m["wall_s"])' "$meta_file")
  PAGES_OK="$(python3 - "$OUT_FILE" <<'PY'
import json, sys
ok = 0
for line in open(sys.argv[1], encoding="utf-8"):
    line = line.strip()
    if not line.startswith("{"):
        continue
    rec = json.loads(line)
    if "url" in rec and rec.get("status") == 200 and not rec.get("error"):
        ok += 1
print(ok)
PY
)"
}

# ---- 4. measure -----------------------------------------------------------
printf '\nmeasuring (concurrency %s, retries 0, timeout %s ms, %s repeats, nested batches)\n' \
  "$CONCURRENCY" "$TIMEOUT_MS" "$REPEATS"
declare -A PEAK_MB PEAK_RANGE CHILD_MB WALL PAGES RC_
SIZES=()
for n in $BATCHES; do
  : > "$OUT_DIR/batch-$n.peaks"
  for ((r = 1; r <= REPEATS; r++)); do
    run_batch "$n" "$r"
    printf '%s %s %s %s %s\n' "$PEAK_KB" "$CHILD_KB" "$WALL_S" "$PAGES_OK" "$RC" \
      >> "$OUT_DIR/batch-$n.peaks"
    printf '  batch %-3s run %-2s rc=%s pages_ok=%-3s parent=%s MB child_max=%s MB wall=%ss\n' \
      "$n" "$r" "$RC" "$PAGES_OK" \
      "$(python3 -c "print(f'{${PEAK_KB}/1024:.1f}')")" \
      "$(python3 -c "print(f'{${CHILD_KB}/1024:.1f}')")" "$WALL_S"
  done
  stats="$(python3 - "$OUT_DIR/batch-$n.peaks" <<'PY'
import statistics, sys
rows = [line.split() for line in open(sys.argv[1]) if line.strip()]
peaks = sorted(int(r[0]) / 1024 for r in rows)
children = sorted(int(r[1]) / 1024 for r in rows)
walls = sorted(float(r[2]) for r in rows)
print(f"{statistics.median(peaks):.1f}", f"{peaks[0]:.1f}–{peaks[-1]:.1f}",
      f"{statistics.median(children):.1f}",
      f"{statistics.median(walls):.1f}", min(int(r[3]) for r in rows),
      max(int(r[4]) for r in rows))
PY
)"
  read -r PEAK_MB[$n] PEAK_RANGE[$n] CHILD_MB[$n] WALL[$n] PAGES[$n] RC_[$n] <<<"$stats"
  SIZES+=("$n")
done

BASELINE="${SIZES[0]}"
printf '\n| batch | pages_ok | parent peak RSS (MB, median of %s) | min–max | delta vs batch %s (MB) | max child peak RSS (MB) | wall (s) |\n' \
  "$REPEATS" "$BASELINE"
printf '|---|---|---|---|---|---|---|\n'
for n in "${SIZES[@]}"; do
  label="$n"
  [ "$n" = "$BASELINE" ] && label="$n (baseline)"
  delta="$(python3 -c 'import sys; print(f"{float(sys.argv[1]) - float(sys.argv[2]):+.1f}")' \
    "${PEAK_MB[$n]}" "${PEAK_MB[$BASELINE]}")"
  printf '| %s | %s | %s | %s | %s | %s | %s |\n' \
    "$label" "${PAGES[$n]}" "${PEAK_MB[$n]}" "${PEAK_RANGE[$n]}" "$delta" \
    "${CHILD_MB[$n]}" "${WALL[$n]}"
done

{
  printf '{\n  "artifact": "%s",\n  "commit": "%s",\n  "corpus": "%s",\n' \
    "$ARTIFACT" "$COMMIT" "$CORPUS"
  printf '  "concurrency": %s,\n  "repeats": %s,\n  "baseline_batch": %s,\n  "batches": {\n' \
    "$CONCURRENCY" "$REPEATS" "$BASELINE"
  first=1
  for n in "${SIZES[@]}"; do
    [ "$first" -eq 1 ] || printf ',\n'
    first=0
    printf '    "%s": {"pages_ok": %s, "parent_peak_rss_mb_median": %s, "parent_peak_rss_mb_minmax": "%s", "child_peak_rss_mb_median": %s, "wall_s_median": %s, "rc": %s}' \
      "$n" "${PAGES[$n]}" "${PEAK_MB[$n]}" "${PEAK_RANGE[$n]}" "${CHILD_MB[$n]}" "${WALL[$n]}" "${RC_[$n]}"
  done
  printf '\n  }\n}\n'
} > "$OUT_DIR/summary.json"
python3 -c 'import json,sys;json.load(open(sys.argv[1]));print("summary OK  "+sys.argv[1])' "$OUT_DIR/summary.json" \
  || die "summary.json is not valid JSON"
printf 'raw JSONL + meta + stderr per run: %s\n' "$OUT_DIR"
