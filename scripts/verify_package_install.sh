#!/usr/bin/env bash
# verify_package_install.sh — WKA49. Prove a packaged .deb/.rpm installs and
# that the installed engine runs, without a container: the package is unpacked
# (and for .deb also *registered* by dpkg) into a throw-away root, then the
# binary is executed from its installed path.
#
#   scripts/verify_package_install.sh dist/kyvelix_0.1.0_amd64.deb
#   scripts/verify_package_install.sh dist/kyvelix-0.1.0-1.x86_64.rpm
#
# Checks: file list, declared dependencies, provenance files (SHA256SUMS,
# build-info.txt, source-commit.txt) inside /usr/share/doc/kyvelix, payload
# hashes against the shipped SHA256SUMS, then `kyvelix --version` and
# `kyvelix --build-info` from <root>/usr/local/bin/kyvelix.
set -euo pipefail

PKG="${1:?usage: verify_package_install.sh <package.deb|package.rpm>}"
[ -f "$PKG" ] || { echo "verify: no such package: $PKG" >&2; exit 1; }
# Absolute path: the rpm branch changes directory before calling rpm2cpio, and
# a relative path (dist/…) would resolve against the unpacked root instead of
# the caller's cwd (WKA49 CI finding).
PKG="$(cd "$(dirname "$PKG")" && pwd)/$(basename "$PKG")"

ROOT="$(mktemp -d /tmp/kyvelix-verify.XXXXXX)"
trap 'rm -rf "$ROOT"' EXIT
fails=0
ok()   { echo "   ok   $*"; }
bad()  { echo "   FAIL $*"; fails=$((fails+1)); }
check(){ if eval "$1"; then ok "$2"; else bad "$2"; fi; }

echo "== $PKG"
echo "-- payload list"
case "$PKG" in
  *.deb)
    dpkg-deb -I "$PKG" | sed 's/^/   /'
    dpkg-deb -c "$PKG" | awk '{print "   "$6}' | sed 's/^ *//' | grep -v '^$' | sed 's/^/   /'
    echo "-- dpkg database install into $ROOT (no system files touched)"
    mkdir -p "$ROOT/var/lib/dpkg/info" "$ROOT/var/lib/dpkg/updates" "$ROOT/var/log"
    : > "$ROOT/var/lib/dpkg/status"
    dpkg --root="$ROOT" --force-not-root --force-bad-path --force-depends \
         --force-script-chrootless --install "$PKG" >"$ROOT/dpkg.log" 2>&1 \
      && ok "dpkg --install registered the package" \
      || { bad "dpkg --install failed"; sed 's/^/     /' "$ROOT/dpkg.log" | tail -20; }
    check "[ \"\$(dpkg-query --admindir=$ROOT/var/lib/dpkg -W -f='\${Status}' kyvelix 2>/dev/null)\" = 'install ok installed' ]" \
          "dpkg status = install ok installed"
    ;;
  *.rpm)
    rpm -qpi "$PKG" 2>/dev/null | sed 's/^/   /' || echo "   (rpm -qpi unavailable)"
    echo "-- rpm requires: $(rpm -qpR "$PKG" 2>/dev/null | tr '\n' ' ')"
    echo "-- payload list"
    rpm -qpl "$PKG" 2>/dev/null | sed 's/^/   /'
    if command -v rpm2cpio >/dev/null 2>&1 && command -v cpio >/dev/null 2>&1; then
      ( cd "$ROOT" && rpm2cpio "$PKG" | cpio -idm --quiet ) \
        && ok "rpm payload extracted" || bad "rpm payload extraction failed"
    else
      bad "rpm2cpio/cpio missing — cannot unpack the rpm"
    fi
    ;;
  *) echo "verify: unknown package type" >&2; exit 1 ;;
esac

BIN="$ROOT/usr/local/bin/kyvelix"
DOC="$ROOT/usr/share/doc/kyvelix"
HARNESS="kyvelix-wpt kyvelix-gate-runner kyvelix-soak kyvelix-scrape kyvelix-replay"
# WKA68: `kyvelix-fp-lint` is the 7th bin the M6 fp-gate shells out to. Packages
# built from a *pre-WKA68 6-bin artifact* legitimately lack it, so a missing
# linter is a WARNING (with the reason) rather than a hard failure — a present
# one is verified like every other bin.
LINTER="kyvelix-fp-lint"

check "[ -x \"$BIN\" ]" "engine installed at /usr/local/bin/kyvelix"
for h in $HARNESS; do
  check "[ -x \"$ROOT/usr/lib/kyvelix/bin/$h\" ]" "harness bin /usr/lib/kyvelix/bin/$h"
done
if [ -x "$ROOT/usr/lib/kyvelix/bin/$LINTER" ]; then
  ok "harness bin /usr/lib/kyvelix/bin/$LINTER"
else
  echo "   warn /usr/lib/kyvelix/bin/$LINTER absent (pre-WKA68 6-bin artifact —" \
       "fp-gate is then not artifact-executable)" >&2
fi
for f in SHA256SUMS build-info.txt source-commit.txt; do
  check "[ -f \"$DOC/$f\" ]" "provenance /usr/share/doc/kyvelix/$f"
done

if [ -f "$DOC/SHA256SUMS" ] && [ -x "$BIN" ]; then
  want="$(awk '$2=="kyvelix"{print $1}' "$DOC/SHA256SUMS")"
  got="$(sha256sum "$BIN" | cut -d' ' -f1)"
  check "[ -n \"$want\" ] && [ \"$want\" = \"$got\" ]" "installed engine matches SHA256SUMS (${got:0:16}…)"
  for h in $HARNESS $LINTER; do
    [ -x "$ROOT/usr/lib/kyvelix/bin/$h" ] || continue
    want="$(awk -v n="$h" '$2==n{print $1}' "$DOC/SHA256SUMS")"
    got="$(sha256sum "$ROOT/usr/lib/kyvelix/bin/$h" 2>/dev/null | cut -d' ' -f1)"
    [ -n "$want" ] && check "[ \"$want\" = \"$got\" ]" "installed $h matches SHA256SUMS"
  done
fi

echo "-- run the installed engine"
if [ -x "$BIN" ]; then
  ver="$("$BIN" --version 2>&1)"; vrc=$?
  echo "   \$ $BIN --version -> $ver (rc=$vrc)"
  if [ "$vrc" -eq 0 ] && printf '%s' "$ver" | grep -q '^kyvelix '; then
    ok "kyvelix --version runs from the installed path"
  else
    bad "kyvelix --version runs from the installed path (rc=$vrc)"
  fi
  info="$("$BIN" --build-info 2>&1)"; irc=$?
  echo "   \$ $BIN --build-info -> rc=$irc"
  printf '%s\n' "$info" | sed 's/^/     /'
  if [ "$irc" -eq 0 ] && printf '%s' "$info" | grep -q '"target"'; then
    ok "kyvelix --build-info reports a target triple"
  else
    bad "kyvelix --build-info reports a target triple (rc=$irc)"
  fi
  echo "   ldd: $(ldd "$BIN" 2>/dev/null | awk '{print $1}' | tr '\n' ' ')"
else
  bad "engine binary not present in the package"
fi

# WKA68: the M6 fingerprint gate shells out to `kyvelix-fp-lint`, so the
# installed linter must actually execute from its packaged path — otherwise the
# gate is still not artifact-executable even though the bin is in the manifest.
echo "-- run the installed fingerprint linter (M6)"
LINT="$ROOT/usr/lib/kyvelix/bin/kyvelix-fp-lint"
if [ -x "$LINT" ]; then
  lrc=0; lout="$("$LINT" 2>&1)" || lrc=$?
  echo "   \$ $LINT -> rc=$lrc (no report argument => usage, expected 2)"
  printf '%s\n' "$lout" | sed 's/^/     /'
  check "[ \"$lrc\" = 2 ]" "kyvelix-fp-lint exits 2 on missing report argument"
  check "printf '%s' \"$lout\" | grep -q 'Usage:'" "kyvelix-fp-lint prints its usage line"
else
  echo "   warn fingerprint linter not present in the package (pre-WKA68 6-bin artifact)"
fi

echo
if [ "$fails" -eq 0 ]; then
  echo "VERIFY PASS: $PKG installs and the installed kyvelix runs."
  exit 0
fi
echo "VERIFY FAIL: $fails check(s) failed for $PKG"
exit 1
