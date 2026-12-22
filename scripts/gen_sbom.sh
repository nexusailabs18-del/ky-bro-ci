#!/usr/bin/env bash
# gen_sbom.sh [--check] — Generate Software Bill of Materials (SBOM) for KYVELIX
# Uses cargo metadata to emit JSON with name/version/license per crate.
# Output: sbom.json at repo root.
#   --check: regenerate to a temp file and diff against sbom.json (ignoring the
#            `generated` timestamp); exit 0 if fresh, 1 if stale. Writes nothing.

set -euo pipefail

CHECK=0
[ "${1:-}" = "--check" ] && CHECK=1

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

if [ "$CHECK" = "1" ]; then
  echo "Checking SBOM freshness (no write)..."
  TMP="$(mktemp /tmp/kyvelix-sbom.XXXXXX.json)"
  trap 'rm -f "$TMP"' EXIT
  cargo metadata --format-version=1 2>/dev/null | jq -S '
    .packages
    | map({
        name: .name,
        version: .version,
        license: (.license // "unknown"),
        source: (.source // "workspace"),
        dependencies: (.dependencies | map(.name) | unique)
      })
    | sort_by(.name)
    | { packages: . }
  ' > "$TMP"
  if [ ! -f sbom.json ]; then
    echo "SBOM STALE: sbom.json missing (run make sbom)"; exit 1
  fi
  if jq -S 'del(.generated) | { packages: .packages }' sbom.json | diff -q - "$TMP" >/dev/null; then
    echo "SBOM fresh: sbom.json ($(jq '.packages | length' sbom.json) packages)"
  else
    echo "SBOM STALE: sbom.json differs from cargo metadata (run make sbom)"; exit 1
  fi
  exit 0
fi

echo "Generating SBOM from cargo metadata..."

cargo metadata --format-version=1 2>/dev/null | jq '
  .packages
  | map({
      name: .name,
      version: .version,
      license: (.license // "unknown"),
      source: (.source // "workspace"),
      dependencies: (.dependencies | map(.name) | unique)
    })
  | sort_by(.name)
  | { generated: (now | strftime("%Y-%m-%dT%H:%M:%SZ")), packages: . }
' > sbom.json

echo "SBOM generated: sbom.json ($(jq '.packages | length' sbom.json) packages)"
