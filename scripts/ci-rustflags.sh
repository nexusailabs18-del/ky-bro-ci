#!/usr/bin/env bash
# WKA40 — emit CARGO_ENCODED_RUSTFLAGS for a reproducible release build.
#
#   ci-rustflags.sh
#
# The flag list is deliberately *path-independent*: the checkout root and the
# alternate rebuild root are always remapped to the same virtual prefixes
# (`/kyvelix`, `/cargo`), so a build at `/home/runner/work/...` and a build at
# `/tmp/rebuild` hand rustc byte-identical arguments. That matters twice over:
# cargo hashes RUSTFLAGS into its fingerprint, and every absolute path that
# reaches the binary (rustc panic `Location`s, dep registry paths) is rewritten
# to the same value in both builds.
#
# Used by .github/workflows/kybro-ci.yml (build + repro jobs). When
# CARGO_ENCODED_RUSTFLAGS is set, cargo ignores `[build] rustflags`, so the
# lld link flag and the SIMD target-feature set from .cargo/config.toml are
# reproduced here verbatim — keep the two lists in sync.
set -euo pipefail

ROOT="${GITHUB_WORKSPACE:-$PWD}"
CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
ALT_ROOT="${KYV_REPRO_ALT_ROOT:-/tmp/rebuild}"

SEP=$'\x1f'
flags=(
  # lld + an explicit content-derived build-id note (never a random UUID).
  "-Clink-arg=-fuse-ld=lld"
  "-Clink-arg=-Wl,--build-id=sha1"
  # Same SIMD baseline as .cargo/config.toml [build] rustflags.
  "-Ctarget-feature=+sse2,+sse3,+ssse3,+sse4.1,+sse4.2,+avx,+avx2"
  # Path remapping: checkout root, alternate rebuild root, crate registry.
  "--remap-path-prefix=$ROOT=/kyvelix"
  "--remap-path-prefix=$ALT_ROOT=/kyvelix"
  "--remap-path-prefix=$CARGO_HOME_DIR=/cargo"
)
joined="$(IFS="$SEP"; echo "${flags[*]}")"
printf '%s' "$joined"
