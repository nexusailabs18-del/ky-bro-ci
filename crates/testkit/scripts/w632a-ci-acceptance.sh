#!/usr/bin/env bash
# KYVELIX-W632A — CI-artifact production acceptance runner (NO local builds).
#
# Runs the Wave-C production acceptance matrix against a *downloaded* CI
# artifact instead of a locally built tree.  The only inputs are prebuilt
# binaries; this script never invokes cargo/rustc and never writes into the
# repo (all scratch lives under $SCRATCH, default /tmp/opencode/w632a).
#
#   Usage: w632a-ci-acceptance.sh [ARTIFACT_COMMIT_DIR] [--toolbin DIR]
#
#   ARTIFACT_COMMIT_DIR  /mnt/sharedata/kybro-ci-artifacts/<commit>/ containing
#                        kyvelix + kyvelix.sha256 (+ testkit bins once the CI
#                        workflow uploads them — see REQUIRED CI CHANGES below).
#   --toolbin DIR        Directory holding the testkit binaries
#                        (kyvelix-wpt, kyvelix-gate-runner, kyvelix-soak,
#                        kyvelix-scrape, kyvelix-replay). Defaults to the
#                        artifact dir, then $TESTKIT_BIN_DIR, then the newest
#                        /mnt/sharedata/tmp/opencode/target-*/…/release dir.
#
# Stages (each recorded PASS / FAIL / SKIP):
#   1. sha256 pin check of the engine
#   2. glibc compatibility probe (CI runners are newer than this host)
#   3. Document-characterSet-normalization-1/-2  x3  (expect Pass @ 60 s long)
#   4. 2 carried REG x3 (window-extends-event-target, request-reset-attributes)
#   5. gates 7/7 (kyvelix-gate-runner --engine-bin)
#   6. 100-tab soak QJS + JSC (kyvelix-soak, extraction mode, 2 GB budget)
#   7. TTE (kyvelix-scrape x5)
#   8. replay A==C (kyvelix-replay)
#   9. probes (fp-gate.js via node, if present)
#
# ---------------------------------------------------------------------------
# REQUIRED CI CHANGES (report to the .github/workflows/kybro-ci.yml owner;
# this script does NOT edit the workflow).  As of W632A the CI `build` job
# uploads ONLY `artifact/kyvelix` (name: kyvelix-linux-x64).  It does NOT build
# or upload any testkit binary, so stages 3–8 cannot run from the artifact
# alone.  Proposal: add a step to the `build` job that builds the testkit bins
# and copies them next to kyvelix, e.g.
#
#   - name: Build testkit binaries
#     run: cargo build --locked --release -p testkit \
#            --bin kyvelix-wpt --bin kyvelix-gate-runner --bin kyvelix-soak \
#            --bin kyvelix-scrape --bin kyvelix-replay
#   - name: Package testkit
#     run: |
#       cp target/x86_64-unknown-linux-gnu/release/kyvelix-{wpt,gate-runner,soak,scrape,replay} artifact/
#       (cd artifact && sha256sum kyvelix-* > testkit.sha256)
#
# Also note: the artifact is built on ubuntu-latest whose glibc is newer than
# this 24.04/glibc-2.39 host (the W632A artifact needs GLIBC_2.43), so it will
# not execute here; acceptance must run in a matching container or in CI.
# ---------------------------------------------------------------------------
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
ART_ROOT="/mnt/sharedata/kybro-ci-artifacts"
SCRATCH="${SCRATCH:-/tmp/opencode/w632a}"
PORT_CDP="${KYVELIX_WPT_CDP_PORT:-9789}"
PORT_FIX="${KYVELIX_WPT_PORT:-9459}"

mkdir -p "$SCRATCH"
declare -a SUMMARY=()
FAILED=0

record() { # record <stage> <verdict> <detail>
  local stage="$1" verdict="$2" detail="$3"
  SUMMARY+=("$(printf '%-6s %-22s %s' "$verdict" "$stage" "$detail")")
  printf '[%-6s] %-22s %s\n' "$verdict" "$stage" "$detail"
  [ "$verdict" = "FAIL" ] && FAILED=1
  return 0
}

die() { record "$1" FAIL "$2"; finish; exit 1; }

finish() {
  echo
  echo "================ W632A ACCEPTANCE SUMMARY ================"
  printf '%s\n' "${SUMMARY[@]}"
  echo "========================================================="
  if [ "$FAILED" -ne 0 ]; then echo "VERDICT: FAIL"; else echo "VERDICT: PASS"; fi
}

# ---- resolve artifact dir -------------------------------------------------
ART_DIR=""
TOOLBIN=""
while [ $# -gt 0 ]; do
  case "$1" in
    --toolbin) TOOLBIN="$2"; shift 2 ;;
    --*) shift ;;
    *) ART_DIR="$1"; shift ;;
  esac
done
if [ -z "$ART_DIR" ]; then
  ART_DIR="$(ls -1dt "$ART_ROOT"/*/ 2>/dev/null | head -1)"
fi
ART_DIR="${ART_DIR%/}"
[ -d "$ART_DIR" ] || { record "artifact" FAIL "no artifact dir under $ART_ROOT"; finish; exit 1; }

ENGINE="$ART_DIR/kyvelix"

record "artifact-dir" PASS "$ART_DIR"

# ---- stage 1: pin check ---------------------------------------------------
if [ ! -x "$ENGINE" ]; then die "engine-present" "missing executable $ENGINE"; fi
if [ -f "$ART_DIR/kyvelix.sha256" ]; then
  ( cd "$ART_DIR" && sha256sum -c kyvelix.sha256 >/dev/null 2>&1 ) \
    && record "engine-sha256" PASS "$(awk '{print substr($1,1,16)}' "$ART_DIR/kyvelix.sha256")…" \
    || die "engine-sha256" "sha256 mismatch vs kyvelix.sha256"
else
  record "engine-sha256" SKIP "no kyvelix.sha256 in artifact"
fi

# ---- stage 2: glibc compatibility ----------------------------------------
host_glibc="$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')"
req_glibc="$(readelf --version-info "$ENGINE" 2>/dev/null \
             | grep -oE 'GLIBC_2\.[0-9]+' | sort -Vu | tail -1 | sed 's/GLIBC_//')"
if [ -n "$req_glibc" ] && [ -n "$host_glibc" ]; then
  if [ "$(printf '%s\n%s\n' "$req_glibc" "$host_glibc" | sort -V | tail -1)" = "$host_glibc" ]; then
    record "glibc" PASS "needs $req_glibc, host $host_glibc"
  else
    record "glibc" FAIL "artifact needs GLIBC_$req_glibc, host $host_glibc — run in a matching container or in CI"
    echo "BLOCKER: artifact cannot execute on this host; stages 3-9 cannot run." >&2
    finish; exit 1
  fi
else
  record "glibc" SKIP "could not determine glibc requirement"
fi

# ---- resolve testkit binaries --------------------------------------------
if [ -z "$TOOLBIN" ]; then
  for cand in "$ART_DIR" "${TESTKIT_BIN_DIR:-}" \
              "$(ls -1dt /mnt/sharedata/tmp/opencode/target-*/x86_64-unknown-linux-gnu/release 2>/dev/null | head -1)"; do
    [ -n "$cand" ] && [ -x "$cand/kyvelix-wpt" ] && { TOOLBIN="$cand"; break; }
  done
fi
need_bins=(kyvelix-wpt kyvelix-gate-runner kyvelix-soak kyvelix-scrape kyvelix-replay)
missing=()
for b in "${need_bins[@]}"; do
  [ -n "$TOOLBIN" ] && [ -x "$TOOLBIN/$b" ] || missing+=("$b")
done
if [ ${#missing[@]} -ne 0 ]; then
  record "testkit-bins" SKIP "missing: ${missing[*]} (see REQUIRED CI CHANGES in script header)"
else
  record "testkit-bins" PASS "$TOOLBIN"
fi

run_wpt_filter() { # <label> <filter> <runs> <expect>
  local label="$1" filt="$2" runs="$3" expect="$4" i out rc
  [ -n "$TOOLBIN" ] && [ -x "$TOOLBIN/kyvelix-wpt" ] || { record "$label" SKIP "no kyvelix-wpt"; return; }
  for i in $(seq 1 "$runs"); do
    out="$SCRATCH/${label//\//_}-r$i.json"
    WPT_ENGINE_BIN="$ENGINE" KYVELIX_WPT_CDP_PORT="$PORT_CDP" KYVELIX_WPT_PORT="$PORT_FIX" \
      "$TOOLBIN/kyvelix-wpt" --subset dom --filter "$filt" --js-backend jsc \
      --require-engine-env --results "$out" >"$SCRATCH/${label//\//_}-r$i.log" 2>&1
    rc=$?
    if [ $rc -eq 0 ] && grep -qiE "\"status\"[[:space:]]*:[[:space:]]*\"$expect\"" "$out" 2>/dev/null; then
      record "$label r$i" PASS "$expect"
    else
      record "$label r$i" FAIL "rc=$rc (see $out)"
    fi
  done
}

# ---- stage 3: characterSet x3 (long timeout) ------------------------------
# Both files declare <meta name=timeout content=long> -> 60 s budget (W623A).
WPT_TIMEOUT_LONG_MS="${WPT_TIMEOUT_LONG_MS:-60000}" \
  run_wpt_filter "charset-1" "Document-characterSet-normalization-1" 3 Pass
WPT_TIMEOUT_LONG_MS="${WPT_TIMEOUT_LONG_MS:-60000}" \
  run_wpt_filter "charset-2" "Document-characterSet-normalization-2" 3 Pass

# ---- stage 4: 2 carried REG x3 -------------------------------------------
run_wpt_filter "reg-window-et" "window-extends-event-target" 3 Pass
run_wpt_filter "reg-req-reset"  "request-reset-attributes"    3 Pass

# ---- stage 5: gates 7/7 ---------------------------------------------------
if [ -n "$TOOLBIN" ] && [ -x "$TOOLBIN/kyvelix-gate-runner" ]; then
  "$TOOLBIN/kyvelix-gate-runner" --engine-bin "$ENGINE" \
    >"$SCRATCH/gates.log" 2>&1 \
    && record "gates-7/7" PASS "all gates" \
    || record "gates-7/7" FAIL "see $SCRATCH/gates.log"
else
  record "gates-7/7" SKIP "no kyvelix-gate-runner"
fi

# ---- stage 6: 100-tab soak QJS + JSC -------------------------------------
if [ -n "$TOOLBIN" ] && [ -x "$TOOLBIN/kyvelix-soak" ]; then
  for be in qjs jsc; do
    KYVELIX_EXTRACTION_MODE=1 KYVELIX_SOAK_CDP_PORT="${KYVELIX_SOAK_CDP_PORT:-9565}" \
      "$TOOLBIN/kyvelix-soak" --tabs 100 --budget-gb 2 --js-backend "$be" \
      >"$SCRATCH/soak-$be.log" 2>&1 \
      && record "soak-100-$be" PASS "see $SCRATCH/soak-$be.log" \
      || record "soak-100-$be" FAIL "see $SCRATCH/soak-$be.log"
  done
else
  record "soak-100" SKIP "no kyvelix-soak"
fi

# ---- stage 7: TTE ---------------------------------------------------------
if [ -n "$TOOLBIN" ] && [ -x "$TOOLBIN/kyvelix-scrape" ]; then
  "$TOOLBIN/kyvelix-scrape" --engine "$ENGINE" --url "https://example.com" \
    --runs 5 --js-backend qjs --json "$SCRATCH/tte-example.json" \
    >"$SCRATCH/tte.log" 2>&1 \
    && record "tte-example" PASS "see $SCRATCH/tte-example.json" \
    || record "tte-example" FAIL "see $SCRATCH/tte.log"
else
  record "tte" SKIP "no kyvelix-scrape"
fi

# ---- stage 8: replay A==C -------------------------------------------------
if [ -n "$TOOLBIN" ] && [ -x "$TOOLBIN/kyvelix-replay" ]; then
  "$TOOLBIN/kyvelix-replay" --engine "$ENGINE" \
    --fixtures "$REPO_ROOT/tests/replay" --runs 2 --js-backend jsc \
    --json "$SCRATCH/replay.json" \
    >"$SCRATCH/replay.log" 2>&1 \
    && record "replay-A==C" PASS "see $SCRATCH/replay.json" \
    || record "replay-A==C" FAIL "see $SCRATCH/replay.log"
else
  record "replay" SKIP "no kyvelix-replay"
fi

# ---- stage 9: probes (fp-gate.js) ----------------------------------------
PROBE_JS="$REPO_ROOT/tests/fingerprint/fp-gate.js"
if command -v node >/dev/null 2>&1 && [ -f "$PROBE_JS" ]; then
  node "$PROBE_JS" --engine-bin "$ENGINE" >"$SCRATCH/probes.log" 2>&1 \
    && record "probes" PASS "see $SCRATCH/probes.log" \
    || record "probes" FAIL "see $SCRATCH/probes.log"
else
  record "probes" SKIP "node or fp-gate.js unavailable"
fi

finish
exit "$FAILED"
