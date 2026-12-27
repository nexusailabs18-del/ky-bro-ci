#!/usr/bin/env bash
# WKA40 — deterministic build fingerprint block.
#
#   ci-build-info.sh <tree-root> [<target-root>]
#
# Prints one `key: value` line per reproducibility input/output so two builds
# can be compared with `diff`. Nothing here reads the wall clock, so the block
# itself is reproducible: any line that differs between two builds of the same
# commit is a real nondeterminism (toolchain drift, a changed prelude blob, a
# changed lockfile), and the two blocks are byte-identical when the build is
# reproducible.
set -euo pipefail

ROOT="${1:?usage: ci-build-info.sh <tree-root> [<target-root>]}"
TARGET="${2:-$ROOT/target}"
cd "$ROOT"

echo "# kyvelix build fingerprint"
# WKA49: the artifact must describe itself well enough to be packaged on a
# machine that cannot execute it (cross-built binaries). `target_triple` and
# `package_features` are the two facts the .deb/.rpm dependency logic needs:
# a build with `backend-jsc` declares the JavaScriptCoreGTK runtime dep, a
# QuickJS-only build does not. Both lines are derived from checked-in files
# (no clock, no absolute path), so the `repro` job still diffs two
# byte-identical blocks.
echo "target_triple: $(sed -n 's/^target *= *"\(.*\)"/\1/p' .cargo/config.toml | head -1)"
echo "package_features: $(sed -n 's/^default *= *\[\(.*\)\]$/\1/p' crates/kyvelix/Cargo.toml | tr -d ' "' | head -1)"
rustc -vV | sed -n 's/^\(rustc\|binary\|commit-hash\|commit-date\|host\|release\|LLVM version\): *\(.*\)/\1: \2/p'
echo "rustc_release_line: $(rustc -vV | head -1)"
echo "source_date_epoch: ${SOURCE_DATE_EPOCH:-<unset>}"
echo "cargo_lock_sha256: $(sha256sum Cargo.lock | cut -d' ' -f1)"
echo "rust_toolchain_toml_sha256: $(sha256sum rust-toolchain.toml | cut -d' ' -f1)"
echo "cargo_config_toml_sha256: $(sha256sum .cargo/config.toml | cut -d' ' -f1)"
for f in crates/cdp/src/prelude.js crates/cdp/src/prelude_bc.rs crates/cdp/src/prelude_split_bc.bin; do
  [ -f "$f" ] || continue
  echo "$(basename "$f")_sha256: $(sha256sum "$f" | cut -d' ' -f1)"
  echo "$(basename "$f")_bytes: $(stat -c%s "$f")"
done
# Generated-by-build.rs blobs: these must be byte-stable across builds (they
# are produced by cdp/build.rs from checked-in sources).
emit_gen() { # <label> <glob>
  local label="$1" glob="$2" found=0
  while IFS= read -r f; do
    found=1
    echo "${label}_sha256: $(sha256sum "$f" | cut -d' ' -f1)"
    echo "${label}_bytes: $(stat -c%s "$f")"
  done < <(find "$TARGET" -path '*build/cdp*' -name "$glob" -type f 2>/dev/null | sort)
  [ "$found" = "1" ] || echo "${label}_sha256: <absent>"
}
emit_gen prelude_bc_zst 'prelude_bc.zst'
emit_gen prelude_split_main 'prelude_split_main.bin'
emit_gen prelude_split_chunk 'prelude_split_chunk.bin'
