#!/usr/bin/env bash
# build_deb.sh — package the release binary as a .deb via dpkg-deb.
# Usage: make deb   (or: ./scripts/build_deb.sh [DIST_DIR=dist])
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

TARGET_DIR="${CARGO_TARGET_DIR:-target}"
BIN="$TARGET_DIR/x86_64-unknown-linux-gnu/release/kyvelix"
VERSION="$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)"
DIST_DIR="${DIST_DIR:-dist}"

[ -x "$BIN" ] || { echo "release binary missing: $BIN (run make build first)" >&2; exit 1; }
command -v dpkg-deb >/dev/null 2>&1 || { echo "dpkg-deb not installed" >&2; exit 1; }

STAGE="$(mktemp -d /tmp/kyvelix-deb.XXXXXX)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/DEBIAN" "$STAGE/usr/local/bin" "$STAGE/usr/share/doc/kyvelix"
install -m 755 "$BIN" "$STAGE/usr/local/bin/kyvelix"
# KYVELIX-W444A (after W439A): JavaScriptCore is loaded LAZILY with dlopen()
# on the first JSC runtime, so `libjavascriptcoregtk-4.1` is NO LONGER a
# DT_NEEDED entry in the binary — a `readelf -d` / `ldd` probe cannot see the
# dependency anymore. The runtime dependency is therefore declared from the
# build feature set instead:
#   * `backend-jsc` compiled in (bin default feature set) -> Depends on
#     libjavascriptcoregtk-4.1-0 explicitly (that package pulls its own
#     ICU/GLib runtime graph transitively; no extra libicu/libglib2.0 lines
#     are needed on Debian/Ubuntu).
#   * `--no-default-features` QuickJS-only build -> no JSC Depends line.
# Detection order:
#   1. KYVELIX_PACKAGE_JSC=1|0 explicit override (use for cross-packaged
#      binaries that cannot be executed on the build host);
#   2. `$BIN --build-info` -> JSON `features` field contains "backend-jsc"
#      (deterministic build stamp, W186A);
#   3. fallback: QuickJS-only (no JSC dependency) — pass KYVELIX_PACKAGE_JSC=1
#      if the binary could not be queried.
has_backend_jsc() {
  case "${KYVELIX_PACKAGE_JSC:-}" in
    1|true|yes|on) return 0 ;;
    0|false|no|off) return 1 ;;
  esac
  local info
  if info="$("$BIN" --build-info 2>/dev/null)"; then
    printf '%s' "$info" | grep -q '"features"[^}]*backend-jsc' && return 0
    return 1
  fi
  return 1
}

JSC_DEPS=""
if has_backend_jsc; then
  JSC_DEPS="libjavascriptcoregtk-4.1-0"
fi
{
  echo "Package: kyvelix"
  echo "Version: $VERSION"
  echo "Architecture: amd64"
  echo "Maintainer: KYVELIX Team"
  echo "Section: web"
  echo "Priority: optional"
  [ -n "$JSC_DEPS" ] && echo "Depends: $JSC_DEPS"
  echo "Description: KYVELIX stealth browser engine (CDP, Chrome 131 parity)"
  echo " Headless Chromium-parity engine speaking CDP pinned to Chrome-for-Testing 131."
} > "$STAGE/DEBIAN/control"
[ -f ../readme.md ] && cp ../readme.md "$STAGE/usr/share/doc/kyvelix/README.md"
[ -f sbom.json ] && cp sbom.json "$STAGE/usr/share/doc/kyvelix/sbom.json"

mkdir -p "$DIST_DIR"
dpkg-deb --root-owner-group --build "$STAGE" "$DIST_DIR/kyvelix_${VERSION}_amd64.deb"
echo "deb created: $DIST_DIR/kyvelix_${VERSION}_amd64.deb"
