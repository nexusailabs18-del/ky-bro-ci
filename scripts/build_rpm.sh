#!/usr/bin/env bash
# build_rpm.sh — WKA49 thin wrapper: build an .rpm from the release artifact.
# The real work lives in package_release.sh. If rpmbuild is missing the spec is
# still written to DIST_DIR and the precise blocker is printed (exit 1).
#
# Usage: make rpm         (or: ./scripts/build_rpm.sh [DIST_DIR=dist])
#   KYVELIX_ARTIFACT_DIR=/mnt/.../kyvelix-linux-x64 ./scripts/build_rpm.sh
set -euo pipefail
exec "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/package_release.sh" rpm
