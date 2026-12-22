#!/usr/bin/env bash
# build_rpm.sh — package the release binary as an .rpm.
# If rpmbuild is missing (as on the current VPS), writes a ready-to-use
# kyvelix.spec template into DIST_DIR and exits 1 with the precise blocker.
# Usage: make rpm   (or: ./scripts/build_rpm.sh [DIST_DIR=dist])
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

TARGET_DIR="${CARGO_TARGET_DIR:-target}"
BIN="$TARGET_DIR/x86_64-unknown-linux-gnu/release/kyvelix"
VERSION="$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)"
DIST_DIR="${DIST_DIR:-dist}"

[ -x "$BIN" ] || { echo "release binary missing: $BIN (run make build first)" >&2; exit 1; }
mkdir -p "$DIST_DIR"

# KYVELIX-W444A (after W439A): JavaScriptCore is loaded LAZILY with dlopen()
# on the first JSC runtime, so `libjavascriptcoregtk-4.1` is NO LONGER a
# DT_NEEDED entry in the binary — a `readelf -d` / `ldd` probe cannot see the
# dependency anymore. The runtime dependency is therefore declared from the
# build feature set instead:
#   * `backend-jsc` compiled in (bin default feature set) -> Requires
#     javascriptcoregtk4.1 (the Fedora/RHEL package providing
#     libjavascriptcoregtk-4.1.so.0; it pulls glib2/ICU transitively).
#   * `--no-default-features` QuickJS-only build -> no JSC Requires line.
# Detection order:
#   1. KYVELIX_PACKAGE_JSC=1|0 explicit override (cross-packaged binaries);
#   2. `$BIN --build-info` JSON `features` contains "backend-jsc";
#   3. fallback: QuickJS-only (no JSC dependency).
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

JSC_REQ=""
if has_backend_jsc; then
  JSC_REQ="javascriptcoregtk4.1"
fi

SPEC="$DIST_DIR/kyvelix.spec"
{
  cat <<EOF
Name:           kyvelix
Version:        $VERSION
Release:        1%{?dist}
Summary:        KYVELIX stealth browser engine (CDP, Chrome 131 parity)
License:        MIT OR Apache-2.0
EOF
  [ -n "$JSC_REQ" ] && echo "Requires:      $JSC_REQ"
  cat <<EOF
%description
Headless Chromium-parity engine speaking CDP pinned to Chrome-for-Testing 131.
%install
install -Dpm 755 %{_builddir}/kyvelix %{buildroot}/usr/local/bin/kyvelix
%files
/usr/local/bin/kyvelix
EOF
} > "$SPEC"

if ! command -v rpmbuild >/dev/null 2>&1; then
  echo "BLOCKER: rpmbuild is not installed on this host — cannot build .rpm here." >&2
  echo "  Fix: run on a RHEL/Fedora CI runner (dnf install rpm-build), or use 'alien' to convert the .deb." >&2
  echo "  Spec template written: $SPEC" >&2
  exit 1
fi

STAGE="$(mktemp -d /tmp/kyvelix-rpm.XXXXXX)"
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}
cp "$BIN" "$STAGE/BUILD/kyvelix"
cp "$SPEC" "$STAGE/SPECS/"
rpmbuild -bb --define "_topdir $STAGE" "$SPEC"
cp "$STAGE"/RPMS/x86_64/kyvelix-*.rpm "$DIST_DIR/"
echo "rpm created: $DIST_DIR/kyvelix-${VERSION}-1.*.x86_64.rpm"
