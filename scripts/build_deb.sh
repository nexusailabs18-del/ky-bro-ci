#!/usr/bin/env bash
# build_deb.sh — WKA49 thin wrapper: build a .deb from the release artifact.
# The real work lives in package_release.sh (artifact checksum verification,
# 6-bin payload, JSC dependency detection, provenance files inside the package).
#
# Usage: make deb        (or: ./scripts/build_deb.sh [DIST_DIR=dist])
#   KYVELIX_ARTIFACT_DIR=/mnt/.../kyvelix-linux-x64 ./scripts/build_deb.sh
set -euo pipefail
exec "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/package_release.sh" deb
