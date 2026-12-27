#!/usr/bin/env bash
# ci-cross-attempt.sh — WKA49 platform-matrix probe for a non-host Rust target.
#
#   scripts/ci-cross-attempt.sh <rust-target-triple>
#
# Attempts a REAL release build of the engine for the target and prints a
# machine-readable verdict:
#
#   CROSS VERDICT <triple>: SUPPORTED  <size> B sha256=<...>
#   CROSS VERDICT <triple>: UNSUPPORTED — <first compiler error>
#
# Exit status: 0 on SUPPORTED, 1 on UNSUPPORTED (the CI job sets
# `continue-on-error: true`, so an unsupported target is a *documented result*,
# not a broken pipeline — the step stays red and the blocker is in the log).
#
# What it sets up (all of it is cross-build plumbing the vendored C deps need):
#   * `rustup target add <triple>`
#   * CC_/CXX_/AR_ for the `cc` crate (quickjs-ng shim, kyvelix C shims)
#   * a generated CMake toolchain file for the vendored BoringSSL build
#   * CARGO_ENCODED_RUSTFLAGS that REPLACE the workspace `[build] rustflags`
#     (those pin x86_64 SIMD: `+avx2` is not a valid aarch64 target feature)
#   * `--no-default-features`: the `backend-jsc` default feature links the
#     *system* JavaScriptCoreGTK, which only exists for the host architecture,
#     so a cross target is by definition a QuickJS-only build.
set -euo pipefail

TRIPLE="${1:?usage: ci-cross-attempt.sh <rust-target-triple>}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

LOG="$(mktemp -t kyvelix-cross-XXXXXX.log)"
trap 'rm -f "$LOG"' EXIT

verdict() { # <verdict> <detail>
  echo "CROSS VERDICT $TRIPLE: $1 — $2"
  if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
    printf '| `%s` | **%s** | %s |\n' "$TRIPLE" "$1" "$2" >> "$GITHUB_STEP_SUMMARY"
  fi
}

# ---------------------------------------------------------------------------
# WKA57: symbol-level diagnosis of the vendored-BoringSSL prefix step.
# Prints what the host binutils and the target binutils each see in the built
# archives, the globals that are still unprefixed, and whether every
# `kyv_bsl_*` name the Rust FFI links against is actually defined. Runs whether
# the final link succeeded or not, so a failure always carries its evidence.
# ---------------------------------------------------------------------------
wka57_symbol_diag() {
  local dir a t d p s req defined miss=0
  local TNM="${CROSS_NM:-nm}"
  local TAR="${CROSS_AR:-ar}"
  local TOC="${CROSS_OBJCOPY:-objcopy}"
  dir="$(find "target/$TRIPLE/release/build" -maxdepth 6 -name 'libboringssl_ssl.a' -printf '%h\n' 2>/dev/null | head -1)" || true
  if [ -z "$dir" ]; then
    echo "== WKA57 diag: no BoringSSL archive under target/$TRIPLE (build never reached the prefix step)"
    return 0
  fi
  echo "== WKA57 diag: $dir"
  for a in "$dir/libboringssl_ssl.a" "$dir/libboringssl_crypto.a"; do
    [ -f "$a" ] || continue
    echo "-- $(basename "$a"): $("$TAR" t "$a" 2>/dev/null | wc -l) members, $(stat -c%s "$a") B"
    for t in nm "$TNM"; do
      command -v "$t" >/dev/null 2>&1 || continue
      d=$("$t" "$a" 2>/dev/null | awk 'NF==3 && $2 ~ /^[A-Z]+$/ && $2 != "U" {print $3}' | sort -u | wc -l) || true
      p=$("$t" "$a" 2>/dev/null | awk 'NF==3 && $2 ~ /^[A-Z]+$/ && $2 != "U" && $3 ~ /^kyv_bsl_/ {print $3}' | sort -u | wc -l) || true
      echo "   $t: distinct defined globals=$d prefixed=$p unprefixed=$((d - p))"
    done
  done
  for s in SSL_new SSL_CTX_new SSL_set_alps_use_new_codepoint ERR_get_error; do
    printf '   [%s] host-nm: %s\n' "$s" "$(nm "$dir/libboringssl_ssl.a" "$dir/libboringssl_crypto.a" 2>&1 | grep -m1 -E "(^| )(kyv_bsl_)?$s\$" | tr -s ' ' || true)"
    printf '   [%s] %s: %s\n' "$s" "$TNM" "$("$TNM" "$dir/libboringssl_ssl.a" "$dir/libboringssl_crypto.a" 2>&1 | grep -m1 -E "(^| )(kyv_bsl_)?$s\$" | tr -s ' ' || true)"
  done
  req="$(grep -rho 'link_name = "kyv_bsl_[A-Za-z0-9_]*"' crates third_party/boringssl/src 2>/dev/null \
         | sed 's/.*"\(kyv_bsl_[A-Za-z0-9_]*\)"/\1/' | sort -u)" || true
  defined="$("$TNM" "$dir"/libboringssl_ssl.a "$dir"/libboringssl_crypto.a 2>/dev/null \
             | awk 'NF==3 && $2 ~ /^[A-Z]+$/ {print $3}' | sort -u)" || true
  for s in $req; do
    if ! printf '%s\n' "$defined" | grep -qx "$s"; then
      echo "   MISSING required symbol: $s"
      miss=$((miss + 1))
    fi
  done
  echo "   required kyv_bsl_* symbols: $(printf '%s\n' "$req" | wc -l), undefined in the archives: $miss"

  # WKA57 A/B — the mechanism proof, with symbol lists. Reproduce the
  # pre-WKA57 code path on a *copy* of the archive: undo the prefix with the
  # TARGET objcopy, then re-apply it with the HOST objcopy (exactly what
  # build.rs did before this wave) and view the result with the TARGET nm.
  local work ab
  work="$(mktemp -d)" || true
  ab="$work/ab.a"
  if cp "$dir/libboringssl_ssl.a" "$ab" 2>/dev/null; then
    "$TNM" "$ab" 2>/dev/null \
      | awk 'NF==3 && $2 ~ /^[A-Z]+$/ && $2 != "U" && $3 ~ /^kyv_bsl_/ {print $3" "substr($3,9)}' \
      | sort -u > "$work/rev.map" || true
    if "$TOC" --redefine-syms="$work/rev.map" "$ab" 2>"$work/rev.err"; then
      local before after idxbefore idxafter
      before=$("$TNM" "$ab" 2>/dev/null | awk 'NF==3 && $2 ~ /^[A-Z]+$/ && $2 != "U" {print $3}' | sort -u | wc -l) || true
      idxbefore=$("$TNM" -s "$ab" 2>/dev/null | sed -n '/^Archive index:/,/^$/p' | grep -c ' in ' || true)
      "$TNM" "$ab" 2>/dev/null \
        | awk 'NF==3 && $2 ~ /^[A-Z]+$/ && $2 != "U" {print $3" kyv_bsl_"$3}' \
        | sort -u > "$work/fwd.map" || true
      objcopy --redefine-syms="$work/fwd.map" "$ab" >/dev/null 2>"$work/host.err" \
        || echo "   [A/B] HOST objcopy rejected the aarch64 archive: $(head -2 "$work/host.err" | tr '\n' ' ')"
      after=$("$TNM" "$ab" 2>/dev/null | awk 'NF==3 && $2 ~ /^[A-Z]+$/ && $2 != "U" {print $3}' | sort -u | wc -l) || true
      idxafter=$("$TNM" -s "$ab" 2>/dev/null | sed -n '/^Archive index:/,/^$/p' | grep -c ' in ' || true)
      echo "   [A/B] unprefixed archive:            defined=$before archive-index=$idxbefore"
      echo "   [A/B] after HOST objcopy rename:     defined=$after archive-index=$idxafter"
      "$TNM" "$ab" 2>/dev/null \
        | awk 'NF==3 && $2 ~ /^[A-Z]+$/ && $2 != "U" && $3 !~ /^kyv_bsl_/ {print $3}' \
        | sort -u > "$work/still" || true
      local nstill
      nstill=$(wc -l < "$work/still") || true
      echo "   [A/B] still unprefixed after the HOST rename: $nstill of $after (host objcopy exited 0)"
      echo "   [A/B] first 40: $(head -40 "$work/still" | tr '\n' ' ')"
    else
      echo "   [A/B] target objcopy failed to un-prefix the copy: $(head -2 "$work/rev.err" | tr '\n' ' ')"
    fi
  fi
  rm -rf "$work"
}

# ---------------------------------------------------------------------------
# 0. Never claim support for a host we cannot even describe.
# ---------------------------------------------------------------------------
echo "== target: $TRIPLE   host: $(rustc -vV | sed -n 's/^host: *//p')"

case "$TRIPLE" in
  *apple-darwin)
    verdict UNSUPPORTED "cannot be built on Linux: needs the macOS SDK + osxcross (ld64, Apple's clang, libSystem/CoreFoundation stubs). No open toolchain exists for it, and the vendored C deps (BoringSSL via CMake, QuickJS via cc) would need the SDK headers too. Darwin is UNSUPPORTED."
    exit 1 ;;
  *windows-msvc)
    verdict UNSUPPORTED "MSVC link.exe + the Windows SDK are Windows-only; build on a windows-latest runner instead."
    exit 1 ;;
esac

# ---------------------------------------------------------------------------
# 1. Rust std for the target.
# ---------------------------------------------------------------------------
if ! rustup target list --installed 2>/dev/null | grep -qx "$TRIPLE"; then
  echo "== rustup target add $TRIPLE"
  rustup target add "$TRIPLE" 2>&1 | sed 's/^/   /'
fi
rustup target list --installed 2>/dev/null | grep -qx "$TRIPLE" \
  || { verdict UNSUPPORTED "rustup target add $TRIPLE failed"; exit 1; }

# ---------------------------------------------------------------------------
# 2. C cross toolchain (vendored quickjs-ng + BoringSSL are C/C++).
# ---------------------------------------------------------------------------
CROSS_CC=""; CROSS_CXX=""; CROSS_AR=""; CROSS_RANLIB=""; CROSS_NM=""; CROSS_OBJCOPY=""; SYSROOT=""; EXTRA_RUSTFLAGS=""; USE_LLD=0
case "$TRIPLE" in
  aarch64-unknown-linux-gnu)
    CROSS_CC=aarch64-linux-gnu-gcc; CROSS_CXX=aarch64-linux-gnu-g++
    CROSS_AR=aarch64-linux-gnu-ar;   CROSS_RANLIB=aarch64-linux-gnu-ranlib
    # WKA57: target binutils for the vendored-BoringSSL symbol-prefix step.
    CROSS_NM=aarch64-linux-gnu-nm;   CROSS_OBJCOPY=aarch64-linux-gnu-objcopy
    SYSROOT=/usr/aarch64-linux-gnu
    # aarch64 has no x86 SIMD feature set to restore; NEON is baseline.
    #
    # Linker: the cross gcc's own bfd `ld` links, but it is order-sensitive
    # about archive members and fails on the BoringSSL archives with
    # `undefined reference to kyv_bsl_SSL_SESSION_free` (the symbol-prefixed
    # members are not re-scanned). lld handles it — but `-fuse-ld=lld` makes
    # the cross gcc look for `aarch64-linux-gnu-ld.lld`, which the `lld`
    # package does not install, hence the symlink.
    if command -v ld.lld >/dev/null 2>&1; then
      if [ ! -e /usr/bin/aarch64-linux-gnu-ld.lld ]; then
        sudo ln -sf "$(command -v ld.lld)" /usr/bin/aarch64-linux-gnu-ld.lld 2>/dev/null \
          || ln -sf "$(command -v ld.lld)" /usr/bin/aarch64-linux-gnu-ld.lld 2>/dev/null \
          || true
      fi
      [ -e /usr/bin/aarch64-linux-gnu-ld.lld ] && USE_LLD=1
    fi
    echo "== lld for aarch64: $([ "$USE_LLD" = 1 ] && echo 'ld.lld (symlinked)' || echo 'not available — using the cross binutils ld')"
    ;;
  x86_64-unknown-linux-musl)
    if command -v musl-gcc >/dev/null 2>&1; then CROSS_CC=musl-gcc
    elif command -v zig >/dev/null 2>&1; then CROSS_CC="zig cc"
    else
      verdict UNSUPPORTED "no musl C compiler (musl-gcc from musl-tools, or zig) — the vendored C deps (quickjs-ng via cc, BoringSSL via CMake) cannot be compiled for musl"
      exit 1
    fi
    CROSS_CXX="$CROSS_CC"; CROSS_AR=ar; CROSS_RANLIB=ranlib
    # Static musl (no dynamic loader, no system libs) + the same x86_64 SIMD
    # baseline as the host build: the workspace graph pulls `simd-json`, whose
    # lib.rs hard-errors without SSE4.2/AVX (`compile_error!("Please compile
    # with a simd compatible cpu setting")`) — dropping the SIMD features to
    # dodge the aarch64 problem breaks x86_64-musl instead.
    EXTRA_RUSTFLAGS="-Ctarget-feature=+sse2,+sse3,+ssse3,+sse4.1,+sse4.2,+avx,+avx2 -Ctarget-feature=+crt-static"
    ;;
  *)
    verdict UNSUPPORTED "no cross-toolchain rule for this triple in ci-cross-attempt.sh"
    exit 1 ;;
esac

if ! command -v "${CROSS_CC%% *}" >/dev/null 2>&1; then
  verdict UNSUPPORTED "C cross compiler '${CROSS_CC}' not found on PATH"
  exit 1
fi
echo "== C cross compiler: $CROSS_CC   sysroot: ${SYSROOT:-<default>}"

# ---------------------------------------------------------------------------
# 3. CMake toolchain file for vendored BoringSSL.
#    The `cmake` crate honours the generic CMAKE_TOOLCHAIN_FILE env var, so
#    this needs no change in third_party/boringssl/build.rs.
# ---------------------------------------------------------------------------
TCF="$(mktemp -t kyvelix-cmake-toolchain-XXXXXX.cmake)"
trap 'rm -f "$LOG" "$TCF"' EXIT
{
  echo "set(CMAKE_SYSTEM_NAME Linux)"
  echo "set(CMAKE_SYSTEM_PROCESSOR $([ "$TRIPLE" = aarch64-unknown-linux-gnu ] && echo aarch64 || echo x86_64))"
  echo "set(CMAKE_C_COMPILER $CROSS_CC)"
  echo "set(CMAKE_CXX_COMPILER $CROSS_CXX)"
  echo "set(CMAKE_AR $CROSS_AR)"
  echo "set(CMAKE_RANLIB $CROSS_RANLIB)"
  [ -n "$SYSROOT" ] && echo "set(CMAKE_FIND_ROOT_PATH $SYSROOT)"
  echo "set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)"
  echo "set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)"
  echo "set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)"
} > "$TCF"

export CMAKE_TOOLCHAIN_FILE="$TCF"
export CC_aarch64_unknown_linux_gnu="$CROSS_CC"   CXX_aarch64_unknown_linux_gnu="$CROSS_CXX"
export AR_aarch64_unknown_linux_gnu="$CROSS_AR"   CC_x86_64_unknown_linux_musl="$CROSS_CC"
export CXX_x86_64_unknown_linux_musl="$CROSS_CXX" AR_x86_64_unknown_linux_musl="$CROSS_AR"
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="${CROSS_CC%% *}"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=clang

# WKA57: pin the *target* binutils for the BoringSSL symbol-prefix step. The
# build script also resolves `<triple>-nm`/`-objcopy` itself, but exporting the
# cargo env vars makes the choice explicit (and visible in the log) and covers
# a toolchain whose prefixed names differ from the table in build.rs.
if [ -n "$CROSS_NM" ]; then
  TRIPLE_ENV="$(echo "$TRIPLE" | tr 'a-z-' 'A-Z_')"
  for t in "$CROSS_NM" "$CROSS_OBJCOPY" "$CROSS_RANLIB"; do
    command -v "$t" >/dev/null 2>&1 \
      || { verdict UNSUPPORTED "target binutils '$t' not installed — the BoringSSL symbol-prefix step cannot rewrite a foreign-architecture archive without it (host nm/objcopy silently leave part of it unprefixed, which is the WKA49 aarch64 link failure)"; exit 1; }
  done
  export "CARGO_TARGET_${TRIPLE_ENV}_NM=$CROSS_NM"
  export "CARGO_TARGET_${TRIPLE_ENV}_OBJCOPY=$CROSS_OBJCOPY"
  export "CARGO_TARGET_${TRIPLE_ENV}_RANLIB=$CROSS_RANLIB"
  echo "== target binutils: $CROSS_NM / $CROSS_OBJCOPY / $CROSS_RANLIB ($($CROSS_NM --version | head -1))"
fi

# The workspace `[build] rustflags` pin x86_64 SIMD features and `-fuse-ld=lld`;
# cargo ignores `[build] rustflags` when CARGO_ENCODED_RUSTFLAGS is set, so the
# list is rebuilt per target. aarch64 deliberately does NOT get `-fuse-ld=lld`:
# Ubuntu's aarch64 cross gcc looks for `aarch64-linux-gnu-ld.lld`, which the
# `lld` package does not install, and the link then dies with
# `collect2: fatal error: cannot find 'ld'` (WKA49 finding — everything before
# the final link compiles). Its own binutils `aarch64-linux-gnu-ld` is used.
SEP=$'\x1f'
enc=("-Clink-arg=-Wl,--build-id=sha1")
if [ "${TRIPLE#x86_64-}" != "$TRIPLE" ]; then enc+=("-Clink-arg=-fuse-ld=lld"); fi
if [ "${TRIPLE#aarch64-}" != "$TRIPLE" ] && [ "$USE_LLD" = 1 ]; then enc+=("-Clink-arg=-fuse-ld=lld"); fi
if [ -n "$EXTRA_RUSTFLAGS" ]; then for f in $EXTRA_RUSTFLAGS; do enc+=("$f"); done; fi
export CARGO_ENCODED_RUSTFLAGS="$(IFS="$SEP"; echo "${enc[*]}")"

# ---------------------------------------------------------------------------
# 4. Build the engine (QuickJS-only: the JSC default links a host-arch .so).
# ---------------------------------------------------------------------------
echo "== cargo build --release --target $TRIPLE --no-default-features -p kyvelix"
set +e
CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}" \
  cargo build --locked --release --target "$TRIPLE" --no-default-features \
              -p kyvelix --bin kyvelix 2>&1 | tee "$LOG"
rc=${PIPESTATUS[0]}
set -e

BIN="target/$TRIPLE/release/kyvelix"
if [ "${TRIPLE#aarch64-}" != "$TRIPLE" ]; then wka57_symbol_diag; fi
if [ "$rc" -ne 0 ] || [ ! -f "$BIN" ]; then
  FIRST_ERR="$(grep -m1 -E '^(error|CMake Error|  CMake Error)' "$LOG" | cut -c1-300)"
  [ -n "$FIRST_ERR" ] || FIRST_ERR="build failed (see log above)"
  verdict UNSUPPORTED "$FIRST_ERR"
  echo "   last 15 log lines:"
  tail -15 "$LOG" | sed 's/^/   | /'
  exit 1
fi

SIZE="$(stat -c%s "$BIN")"
SHA="$(sha256sum "$BIN" | cut -d' ' -f1)"
echo "== file: $(file -b "$BIN")"
echo "== ldd:  $(ldd "$BIN" 2>&1 | head -3 | tr '\n' ' ')"

# Binary-sanity evidence for a foreign architecture, then the verdict.
EXEC_EVIDENCE=""
case "$TRIPLE" in
  aarch64-unknown-linux-gnu)
    if command -v aarch64-linux-gnu-readelf >/dev/null 2>&1; then
      echo "== readelf -h (target ELF header):"
      aarch64-linux-gnu-readelf -h "$BIN" | grep -E '^  (Class|Data|Type|Machine|OS/ABI):' | sed 's/^  /   /'
      echo "== interpreter: $(aarch64-linux-gnu-readelf -l "$BIN" | sed -n 's/.*interpreter: \(.*\)\]/\1/p' | head -1)"
      echo "== shared libs: $(aarch64-linux-gnu-readelf -d "$BIN" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p' | tr '\n' ' ')"
      echo "== unresolved kyv_bsl_* in the binary: $(aarch64-linux-gnu-nm -D --undefined-only "$BIN" 2>/dev/null | grep -c kyv_bsl_ || true) (must be 0)"
    fi
    if command -v qemu-aarch64-static >/dev/null 2>&1; then
      QOUT="$(qemu-aarch64-static -L "$SYSROOT" "$BIN" --version 2>&1 | head -3 | tr '\n' ' ')" || true
      echo "== qemu-aarch64-static -L $SYSROOT $BIN --version"
      echo "   ${QOUT:-<no output>}"
      EXEC_EVIDENCE="; qemu --version: ${QOUT:-FAILED}"
    else
      echo "== qemu-aarch64-static not installed: build-only evidence (ELF header + symbol table)"
      EXEC_EVIDENCE="; qemu unavailable"
    fi ;;
esac
verdict SUPPORTED "$SIZE B sha256=$SHA$EXEC_EVIDENCE"
exit 0
