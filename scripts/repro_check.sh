#!/usr/bin/env bash
# repro_check.sh [--check|--full] — reproducible-build verification (M12 release
# checklist, readme §11.4: "reproducibility check (2 builders same sha256)").
#
#   --check (default, fast): verifies the pins that make builds reproducible —
#     Cargo.lock present, rust-toolchain.toml pinned, .cargo/config.toml fixed
#     target, SOURCE_DATE_EPOCH export — and prints the 2-builder procedure.
#   --full (CI release job only, SLOW): builds the release binary twice into
#     separate target dirs with SOURCE_DATE_EPOCH fixed and compares sha256.
set -euo pipefail

MODE="${1:---check}"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

fail() { echo "REPRO CHECK FAIL: $*" >&2; exit 1; }

[ -f Cargo.lock ] || fail "Cargo.lock missing — builds are not pinned"
[ -f rust-toolchain.toml ] || fail "rust-toolchain.toml missing — toolchain not pinned"
grep -q '^target' .cargo/config.toml || fail ".cargo/config.toml has no fixed target"
echo "pins OK: Cargo.lock, rust-toolchain.toml, .cargo/config.toml target"

case "$MODE" in
  --check)
    echo "SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-<unset — release job must export it, e.g. git tag date>}"
    echo "2-builder procedure (CI release job):"
    echo "  builder A: SOURCE_DATE_EPOCH=\$TAG_TS cargo build --release --locked --target x86_64-unknown-linux-gnu"
    echo "  builder B: same, separate clean target dir"
    echo "  compare: sha256sum of both kyvelix binaries must be identical"
    echo "  then: make package SIGN=1 && ./scripts/sign_release.sh dist/*"
    echo "repro --check OK (run --full on the release CI job for the byte-compare)"
    ;;
  --full)
    EPOCH="${SOURCE_DATE_EPOCH:?set SOURCE_DATE_EPOCH (e.g. git tag commit date) for --full}"
    A="$(mktemp -d /tmp/kyvelix-repro-a.XXXXXX)"
    B="$(mktemp -d /tmp/kyvelix-repro-b.XXXXXX)"
    echo "building twice (this is slow — LTO=fat)..."
    CARGO_TARGET_DIR="$A" SOURCE_DATE_EPOCH="$EPOCH" cargo build --release --locked -p kyvelix --target x86_64-unknown-linux-gnu
    CARGO_TARGET_DIR="$B" SOURCE_DATE_EPOCH="$EPOCH" cargo build --release --locked -p kyvelix --target x86_64-unknown-linux-gnu
    HA=$(sha256sum "$A/x86_64-unknown-linux-gnu/release/kyvelix" | cut -d' ' -f1)
    HB=$(sha256sum "$B/x86_64-unknown-linux-gnu/release/kyvelix" | cut -d' ' -f1)
    rm -rf "$A" "$B"
    echo "builder A sha256: $HA"
    echo "builder B sha256: $HB"
    [ "$HA" = "$HB" ] && echo "REPRODUCIBLE" || fail "binaries differ — not reproducible (check SOURCE_DATE_EPOCH, toolchain pin, vendored C builds)"
    ;;
  *) echo "usage: repro_check.sh [--check|--full]" >&2; exit 2 ;;
esac
