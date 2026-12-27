#!/usr/bin/env bash
# package_release.sh — WKA49. Build .deb / .rpm packages from a *release
# artifact* (the 7-bin CI artifact with SHA256SUMS + build-info.txt), not from
# a local target dir. No compilation happens here: this script only stages
# files and calls dpkg-deb / rpmbuild.
#
#   scripts/package_release.sh [deb|rpm|all]     (default: all)
#
# Environment:
#   KYVELIX_ARTIFACT_DIR   artifact dir holding the 7 bins (default: the local
#                          release target dir, so `make deb` still works)
#   DIST_DIR               output dir (default: dist)
#   KYVELIX_PACKAGE_JSC    1|0 to force the JSC runtime dependency, `auto`
#                          (default) to detect it from the artifact
#   KYVELIX_PACKAGE_VERSION override the package version
#
# The JSC (JavaScriptCoreGTK 4.1) dependency is *optional* and cannot be seen
# by `readelf -d`/`ldd` (KYVELIX-W439A made the backend dlopen() the shared
# library on first use), so it is declared from the build's feature set:
#   1. `$KYVELIX_PACKAGE_JSC` explicit override (cross-packaged binaries that
#      cannot be executed on the packaging host);
#   2. the engine's own `--build-info` JSON `features` field (deterministic
#      build stamp, W186A);
#   3. `build-info.txt` `package_features:` line shipped in the artifact
#      (added in WKA49 so an artifact is self-describing without executing it);
#   4. otherwise: package WITHOUT the JSC dependency and print a loud warning.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

FORMAT="${1:-all}"
DIST_DIR="${DIST_DIR:-dist}"
TRIPLE="${KYVELIX_PACKAGE_TRIPLE:-x86_64-unknown-linux-gnu}"
ART_DIR="${KYVELIX_ARTIFACT_DIR:-${CARGO_TARGET_DIR:-target}/$TRIPLE/release}"
VERSION="${KYVELIX_PACKAGE_VERSION:-$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)}"

# WKA68: `kyvelix-fp-lint` is the 7th bin — the M6 fingerprint gate shells out
# to it, so it must travel with the engine or `fp-gate` is not artifact-
# executable (WKA50 §3 item, closed by WKA56's shipped bin + this manifest).
BINS="kyvelix kyvelix-wpt kyvelix-gate-runner kyvelix-soak kyvelix-scrape kyvelix-replay kyvelix-fp-lint"
ENGINE="$ART_DIR/kyvelix"

die() { echo "package_release: $*" >&2; exit 1; }

[ -x "$ENGINE" ] || die "engine binary missing: $ENGINE
  Point KYVELIX_ARTIFACT_DIR at a release artifact (or run make build first)."

# ---------------------------------------------------------------------------
# 1. Verify the artifact before packaging it.
# ---------------------------------------------------------------------------
for b in $BINS; do
  [ -x "$ART_DIR/$b" ] || echo "package_release: WARNING: missing $b in $ART_DIR" >&2
done
if [ -f "$ART_DIR/SHA256SUMS" ]; then
  echo "== verifying artifact checksums ($ART_DIR/SHA256SUMS)"
  ( cd "$ART_DIR" && sha256sum -c --quiet SHA256SUMS ) \
    || die "artifact checksum verification FAILED — refusing to package a corrupt artifact"
  echo "   artifact verified: $(grep -c . "$ART_DIR/SHA256SUMS") files"
else
  echo "package_release: WARNING: no SHA256SUMS in $ART_DIR (packaging unverified binaries)" >&2
fi

# ---------------------------------------------------------------------------
# 2. Architecture + JSC dependency detection.
# ---------------------------------------------------------------------------
BUILD_JSON=""
if BUILD_JSON="$("$ENGINE" --build-info 2>/dev/null)"; then :; else BUILD_JSON=""; fi

DETECTED_TRIPLE=""
if [ -n "$BUILD_JSON" ]; then
  DETECTED_TRIPLE="$(printf '%s' "$BUILD_JSON" | sed -n 's/.*"target": *"\([^"]*\)".*/\1/p')"
elif [ -f "$ART_DIR/build-info.txt" ]; then
  DETECTED_TRIPLE="$(sed -n 's/^target_triple: *//p' "$ART_DIR/build-info.txt" | head -1)"
fi
[ -n "$DETECTED_TRIPLE" ] && TRIPLE="$DETECTED_TRIPLE"

case "$TRIPLE" in
  x86_64-unknown-linux-gnu)  DEB_ARCH=amd64;  RPM_ARCH=x86_64 ;;
  aarch64-unknown-linux-gnu) DEB_ARCH=arm64;  RPM_ARCH=aarch64 ;;
  x86_64-unknown-linux-musl) DEB_ARCH=amd64;  RPM_ARCH=x86_64 ;;
  *) echo "package_release: WARNING: unknown triple '$TRIPLE', assuming amd64" >&2
     DEB_ARCH=amd64; RPM_ARCH=x86_64 ;;
esac

has_backend_jsc() {
  case "${KYVELIX_PACKAGE_JSC:-auto}" in
    1|true|yes|on) return 0 ;;
    0|false|no|off) return 1 ;;
  esac
  if [ -n "$BUILD_JSON" ] \
     && printf '%s' "$BUILD_JSON" | grep -q '"features": *"[^"]*backend-jsc'; then
    return 0
  fi
  if [ -f "$ART_DIR/build-info.txt" ] \
     && grep -q '^package_features:.*backend-jsc' "$ART_DIR/build-info.txt"; then
    return 0
  fi
  if [ -z "$BUILD_JSON" ] && [ ! -f "$ART_DIR/build-info.txt" ]; then
    echo "package_release: WARNING: cannot determine the feature set (no --build-info," \
         "no build-info.txt) — packaging WITHOUT the JSC dependency." >&2
  fi
  return 1
}

JSC_DEB=""; JSC_RPM=""
if has_backend_jsc; then
  JSC_DEB="libjavascriptcoregtk-4.1-0"
  JSC_RPM="javascriptcoregtk4.1"
  echo "== JSC backend compiled in -> declaring $JSC_DEB / $JSC_RPM"
else
  echo "== no JSC backend in this build -> QuickJS-only package (no JSC dependency)"
fi

# ---------------------------------------------------------------------------
# 3. Stage the payload (identical for both formats).
# ---------------------------------------------------------------------------
STAGE="$(mktemp -d /tmp/kyvelix-pkg.XXXXXX)"
trap 'rm -rf "$STAGE"' EXIT
ROOT="$STAGE/root"
DOCDIR="$ROOT/usr/share/doc/kyvelix"
mkdir -p "$ROOT/usr/local/bin" "$ROOT/usr/lib/kyvelix/bin" "$DOCDIR"

install -m 755 "$ENGINE" "$ROOT/usr/local/bin/kyvelix"
for b in kyvelix-wpt kyvelix-gate-runner kyvelix-soak kyvelix-scrape kyvelix-replay kyvelix-fp-lint; do
  [ -x "$ART_DIR/$b" ] && install -m 755 "$ART_DIR/$b" "$ROOT/usr/lib/kyvelix/bin/$b"
done
# Release provenance travels *inside* the package: the checksum manifest, the
# reproducible-build fingerprint and the exact source commit.
for f in SHA256SUMS build-info.txt source-commit.txt kyvelix.sha256; do
  [ -f "$ART_DIR/$f" ] && install -m 644 "$ART_DIR/$f" "$DOCDIR/$f"
done
[ -f sbom.json ] && install -m 644 sbom.json "$DOCDIR/sbom.json"
for d in docs/text-scraper.md docs/scrape-cli.md; do
  [ -f "$d" ] && install -m 644 "$d" "$DOCDIR/$(basename "$d")"
done

cat > "$DOCDIR/copyright" <<'EOF'
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: kyvelix
Source: https://github.com/nexusailabs18-del/ky-bro-ci
License: MIT or Apache-2.0
EOF

cat > "$DOCDIR/changelog" <<EOF
kyvelix ($VERSION) unstable; urgency=medium

  * Release artifact ${TRIPLE} ($(cat "$ART_DIR/source-commit.txt" 2>/dev/null || echo unknown)).
  * Text scraper: tier-0 extraction, same-origin iframe merge, SSR/hydration
    JSON fallback; no CSS layout / fonts / canvas / WebGL rendering paths.
  * Byte-reproducible build (see build-info.txt), checksums in SHA256SUMS.

 -- KYVELIX Team <team@kyvelix.invalid>  $(date -u -d "@${SOURCE_DATE_EPOCH:-1735689600}" -R 2>/dev/null || echo "Thu, 01 Jan 2026 00:00:00 +0000")
EOF

INSTALLED_KB="$(du -sk "$ROOT" | cut -f1)"

# Deterministic package payload: stamp every staged file with the release
# SOURCE_DATE_EPOCH so a re-package of the same artifact yields the same bytes
# (dpkg-deb and rpmbuild both take file mtimes from the tree).
PKG_EPOCH="${SOURCE_DATE_EPOCH:-1735689600}"
find "$ROOT" -exec touch -h -d "@$PKG_EPOCH" {} + 2>/dev/null || true
export SOURCE_DATE_EPOCH="$PKG_EPOCH"

mkdir -p "$DIST_DIR"

# ---------------------------------------------------------------------------
# 4. .deb
# ---------------------------------------------------------------------------
build_deb() {
  command -v dpkg-deb >/dev/null 2>&1 || die "dpkg-deb not installed (apt-get install dpkg-dev)"
  local debroot="$STAGE/debroot"
  rm -rf "$debroot"; cp -a "$ROOT" "$debroot"
  mkdir -p "$debroot/DEBIAN"
  {
    echo "Package: kyvelix"
    echo "Version: $VERSION"
    echo "Architecture: $DEB_ARCH"
    echo "Maintainer: KYVELIX Team <team@kyvelix.invalid>"
    echo "Section: web"
    echo "Priority: optional"
    echo "Installed-Size: $INSTALLED_KB"
    echo "Homepage: https://github.com/nexusailabs18-del/ky-bro-ci"
    [ -n "$JSC_DEB" ] && echo "Depends: $JSC_DEB"
    echo "Recommends: ca-certificates"
    echo "Description: KYVELIX text-scraper engine (CDP, Chrome 131 network identity)"
    echo " Headless engine that returns the text behind a page's JavaScript: Rust"
    echo " parse -> tier-0 extraction -> same-origin iframe merge -> SSR/hydration"
    echo " JSON fallback -> optional JS escalation. No rendering, CSS layout, font,"
    echo " canvas or WebGL product paths."
    echo " ."
    echo " Ships the engine (/usr/local/bin/kyvelix) plus the release harness bins"
    echo " (kyvelix-scrape, -replay, -soak, -gate-runner, -wpt) and the fingerprint"
    echo " linter (kyvelix-fp-lint) in /usr/lib/kyvelix/bin."
    echo " ."
    echo " Speaks CDP pinned to Chrome-for-Testing 131; Playwright, Puppeteer and"
    echo " Selenium connect unchanged."
  } > "$debroot/DEBIAN/control"
  local out="$DIST_DIR/kyvelix_${VERSION}_${DEB_ARCH}.deb"
  dpkg-deb --root-owner-group -Zxz --build "$debroot" "$out" >/dev/null
  echo "== deb created: $out ($(stat -c%s "$out") B)"
  DEB_OUT="$out"
}

# ---------------------------------------------------------------------------
# 5. .rpm
# ---------------------------------------------------------------------------
build_rpm() {
  local spec="$STAGE/kyvelix.spec"
  {
    cat <<EOF
Name:           kyvelix
Version:        $VERSION
Release:        1%{?dist}
Summary:        KYVELIX text-scraper engine (CDP, Chrome 131 network identity)
License:        MIT OR Apache-2.0
URL:            https://github.com/nexusailabs18-del/ky-bro-ci
AutoReqProv:    no
# The payload is the already-built, byte-reproducible artifact: disable every
# rpm post-processing step (strip, build-id relink, script mangling) so the
# packaged bytes are exactly the bytes that were checksum-verified above.
%global __os_install_post %{nil}
%global debug_package %{nil}
%global _build_id_links none
EOF
    [ -n "$JSC_RPM" ] && echo "Requires:       $JSC_RPM"
    cat <<EOF

%description
Headless engine that returns the text behind a page's JavaScript: Rust parse ->
tier-0 extraction -> same-origin iframe merge -> SSR/hydration JSON fallback ->
optional JS escalation. No rendering, CSS layout, font, canvas or WebGL product
paths. Speaks CDP pinned to Chrome-for-Testing 131.

%install
mkdir -p %{buildroot}
cp -a $ROOT/. %{buildroot}/

%files
/usr/local/bin/kyvelix
/usr/lib/kyvelix
/usr/share/doc/kyvelix

%changelog
* $(date -u -d "@${SOURCE_DATE_EPOCH:-1735689600}" '+%a %b %d %Y') KYVELIX Team <team@kyvelix.invalid> - $VERSION-1
- Release artifact $TRIPLE ($(cat "$ART_DIR/source-commit.txt" 2>/dev/null || echo unknown)), byte-reproducible.
EOF
  } > "$spec"

  if ! command -v rpmbuild >/dev/null 2>&1; then
    cp "$spec" "$DIST_DIR/kyvelix.spec"
    echo "package_release: BLOCKER: rpmbuild is not installed on this host." >&2
    echo "  Fix: apt-get install rpm (Debian/Ubuntu) or dnf install rpm-build (RHEL/Fedora)." >&2
    echo "  A ready-to-use spec was written to $DIST_DIR/kyvelix.spec" >&2
    return 1
  fi
  local top="$STAGE/rpmtop"
  mkdir -p "$top"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}
  rpmbuild -bb --quiet \
    --define "_topdir $top" \
    --define "_rpmdir $DIST_DIR" \
    --define "_build_name_fmt %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm" \
    --define "_buildhost reproducible" \
    --define "use_source_date_epoch_as_buildtime 1" \
    --define "clamp_mtime_to_source_date_epoch 1" \
    --target "$RPM_ARCH" \
    "$spec" >/dev/null
  local out
  out="$(ls -t "$DIST_DIR"/kyvelix-*.rpm 2>/dev/null | head -1)"
  [ -n "$out" ] || { echo "package_release: rpmbuild produced no package" >&2; return 1; }
  echo "== rpm created: $out ($(stat -c%s "$out") B)"
  RPM_OUT="$out"
}

DEB_OUT=""; RPM_OUT=""; rc=0
case "$FORMAT" in
  deb) build_deb ;;
  rpm) build_rpm || rc=1 ;;
  all) build_deb; build_rpm || rc=1 ;;
  *) die "unknown format '$FORMAT' (expected deb|rpm|all)" ;;
esac

# ---------------------------------------------------------------------------
# 6. Checksums for the packages themselves (the release ships SHA256SUMS for
#    the bins; the .deb/.rpm get their own manifest).
# ---------------------------------------------------------------------------
MANIFEST="$DIST_DIR/SHA256SUMS.packages"
: > "$MANIFEST"
for p in "$DEB_OUT" "$RPM_OUT"; do
  [ -n "$p" ] && [ -f "$p" ] && ( cd "$DIST_DIR" && sha256sum "$(basename "$p")" >> "$(basename "$MANIFEST")" )
done
if [ -s "$MANIFEST" ]; then
  echo "== package manifest:"
  sed 's/^/   /' "$MANIFEST"
fi
exit $rc
