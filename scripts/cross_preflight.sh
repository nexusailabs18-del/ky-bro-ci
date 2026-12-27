#!/usr/bin/env bash
# cross_preflight.sh <rust-target-triple> — verify a cross build can actually
# link BEFORE cargo runs, so failures produce a precise blocker message.
#
# Checks, in order:
#   1. rust target installed (rustup target list --installed)
#   2. linker required by .cargo/config.toml for that triple
#   3. C toolchain for the vendored C deps (quickjs-ng shim, BoringSSL via
#      cmake) — cross targets need a cross C compiler or zig cc
#
# Exit 0 + "PREFLIGHT PASS" only when the toolchain is complete.
# Current blocker status per target: ../docs/compat-matrix.md
set -euo pipefail

TRIPLE="${1:?usage: cross_preflight.sh <target-triple>}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

fail() { echo "PREFLIGHT FAIL [$TRIPLE]: $*"; exit 1; }

# 1. rust std for the target
if ! rustup target list --installed 2>/dev/null | grep -qx "$TRIPLE"; then
  fail "rust target '$TRIPLE' not installed — run: rustup target add $TRIPLE"
fi

# 2+3. linker and C toolchain per triple
case "$TRIPLE" in
  x86_64-unknown-linux-gnu)
    # rustc finds ld.lld via its sysroot gcc-ld wrapper (rust-lld), so a PATH
    # check is wrong — do a real link test with the configured flag instead.
    T="$(mktemp -d /tmp/kyvelix-preflight.XXXXXX)"
    printf 'fn main(){}\n' > "$T/t.rs"
    if ! rustc -C link-arg=-fuse-ld=lld "$T/t.rs" -o "$T/t" 2>/dev/null; then
      rm -rf "$T"
      fail "rustc cannot link with -fuse-ld=lld (rust-lld missing from sysroot: $(rustc --print sysroot))"
    fi
    rm -rf "$T"
    ;;
  x86_64-unknown-linux-musl)
    command -v clang >/dev/null 2>&1 || fail "clang not found (musl config linker)"
    command -v musl-gcc >/dev/null 2>&1 || command -v zig >/dev/null 2>&1 \
      || fail "no musl C toolchain (musl-gcc/musl-cross, or zig cc) — vendored C deps (quickjs-ng shim, BoringSSL via cmake) cannot compile for musl; static musl build is BLOCKED until a musl cross toolchain is installed"
    ;;
  aarch64-unknown-linux-gnu)
    command -v aarch64-linux-gnu-gcc >/dev/null 2>&1 || command -v zig >/dev/null 2>&1 \
      || fail "no aarch64 C toolchain (aarch64-linux-gnu-gcc or zig cc) — vendored C deps cannot cross-compile; also needs lld for -fuse-ld=lld"
    # WKA57: the vendored-BoringSSL symbol-prefix step rewrites a foreign-arch
    # archive, which host binutils cannot do (WKA49: 3959 vs 4028 globals ⇒
    # `undefined symbol: kyv_bsl_*` at link).
    if command -v aarch64-linux-gnu-gcc >/dev/null 2>&1; then
      for t in aarch64-linux-gnu-nm aarch64-linux-gnu-objcopy aarch64-linux-gnu-ranlib; do
        command -v "$t" >/dev/null 2>&1 \
          || fail "target binutils '$t' missing — the BoringSSL symbol-prefix step needs the aarch64 binutils (apt install binutils-aarch64-linux-gnu); host nm/objcopy silently leave part of the archive unprefixed and the link fails on undefined kyv_bsl_* symbols"
      done
    fi
    ;;
  aarch64-unknown-linux-musl)
    command -v clang >/dev/null 2>&1 || fail "clang not found (musl config linker)"
    command -v aarch64-linux-musl-gcc >/dev/null 2>&1 || command -v zig >/dev/null 2>&1 \
      || fail "no aarch64-musl C toolchain (aarch64-linux-musl-gcc/musl-cross or zig cc) — vendored C deps cannot compile; BLOCKED"
    ;;
  x86_64-pc-windows-msvc)
    fail "MSVC link.exe is not available on a Linux host — use an x86_64-pc-windows-gnu target with x86_64-w64-mingw32-gcc, or a Windows CI runner; vendored C deps also need a Windows C toolchain. BLOCKED on this VPS"
    ;;
  *apple-darwin)
    command -v ld64.lld >/dev/null 2>&1 || command -v ld64 >/dev/null 2>&1 \
      || fail "no osxcross (ld64 + macOS SDK) — darwin cross builds are BLOCKED on Linux without osxcross; vendored C deps also need the SDK clang"
    ;;
  *)
    echo "PREFLIGHT WARN [$TRIPLE]: no specific rule, assuming host toolchain"
    ;;
esac

echo "PREFLIGHT PASS [$TRIPLE]"
