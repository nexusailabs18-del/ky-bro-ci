#!/usr/bin/env bash
# WKA40 — CI reproducibility gate.
#
#   ci-repro-check.sh <shipped-artifact-dir> <rebuilt-bin-dir> [<bin> ...]
#
# Compares an independently rebuilt release tree against the artifact the
# `build` job shipped (all 7 bins by default) and fails the job on any byte
# difference, printing the ELF sections that differ and the first differing
# bytes. See scripts/repro_diff.py for the report format and
# docs/reproducible-builds.md for the full procedure.
set -euo pipefail

SHIPPED="${1:?usage: ci-repro-check.sh <shipped-artifact-dir> <rebuilt-bin-dir> [bins...]}"
REBUILT="${2:?usage: ci-repro-check.sh <shipped-artifact-dir> <rebuilt-bin-dir> [bins...]}"
shift 2
if [ "$#" -gt 0 ]; then
  BINS="$*"
else
  BINS="kyvelix kyvelix-wpt kyvelix-gate-runner kyvelix-soak kyvelix-scrape kyvelix-replay kyvelix-fp-lint"
fi

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
echo "== reproducibility check =="
echo "shipped: $SHIPPED"
echo "rebuilt: $REBUILT"
echo "bins:    $BINS"
echo "SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-<unset>}"

rc=0
for b in $BINS; do
  if [ ! -f "$SHIPPED/$b" ]; then echo "::error::missing shipped $b"; rc=1; continue; fi
  if [ ! -f "$REBUILT/$b" ]; then echo "::error::missing rebuilt $b"; rc=1; continue; fi
  if cmp -s "$SHIPPED/$b" "$REBUILT/$b"; then
    echo "match $b $(sha256sum "$SHIPPED/$b" | cut -d' ' -f1)"
  else
    echo "::error::REPRO MISMATCH: $b"
    rc=1
  fi
done

if [ "$rc" -ne 0 ]; then
  echo
  python3 "$HERE/repro_diff.py" "$SHIPPED" "$REBUILT" $BINS || true
  echo
  echo "--- cmp -l (first 10 differing bytes per bin, byte# is 1-based, values octal)"
  for b in $BINS; do
    cmp -l "$SHIPPED/$b" "$REBUILT/$b" 2>/dev/null | head -10 | sed "s/^/$b /" || true
  done
  echo
  echo "--- build fingerprints"
  for b in $BINS; do
    printf '%s  A(comment)=%s  B(comment)=%s\n' "$b" \
      "$(readelf -p .comment "$SHIPPED/$b" 2>/dev/null | sed -n 's/.*rustc version \(.*\)/\1/p' | head -1)" \
      "$(readelf -p .comment "$REBUILT/$b" 2>/dev/null | sed -n 's/.*rustc version \(.*\)/\1/p' | head -1)"
  done
  exit 1
fi

echo "REPRO OK: all shipped binaries rebuilt byte-identically"
