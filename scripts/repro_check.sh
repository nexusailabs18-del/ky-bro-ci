#!/usr/bin/env bash
# repro_check.sh [--check|--full] — reproducible-build verification (M12 release
# checklist, readme §11.4: "reproducibility check (2 builders same sha256)").
#
#   --check (default, fast): verifies the pins that make builds reproducible —
#     Cargo.lock present, rust-toolchain.toml pinned, .cargo/config.toml fixed
#     target, SOURCE_DATE_EPOCH export — and prints the 2-builder procedure.
#   --full (CI release job only, SLOW): builds the release binaries twice — the
#     second time in a *different absolute directory* — with SOURCE_DATE_EPOCH
#     and the CI rustflags fixed, then compares all 7 bins section-by-section
#     (scripts/repro_diff.py). This is what the CI `repro` job runs.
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
    EPOCH="${SOURCE_DATE_EPOCH:?set SOURCE_DATE_EPOCH (e.g. git log -1 --format=%ct) for --full}"
    # WKA40: build twice in DIFFERENT absolute directories (not just different
    # target dirs) — embedded build paths are the usual reason a rebuild
    # differs, so the second build must live somewhere else entirely.
    ALT="${KYV_REPRO_ALT_ROOT:-$(mktemp -d /tmp/kyvelix-repro-alt.XXXXXX)}"
    export CARGO_ENCODED_RUSTFLAGS="$(bash scripts/ci-rustflags.sh)"
    export SOURCE_DATE_EPOCH="$EPOCH"
    echo "builder A: $REPO_ROOT"
    echo "builder B: $ALT"
    cargo build --release --locked -p kyvelix --bin kyvelix
    cargo build --release --locked -p testkit --bins
    cargo build --release --locked -p fp --bin kyvelix-fp-lint
    mkdir -p "$ALT"
    rsync -a --exclude=target --exclude=.git ./ "$ALT"/
    ( cd "$ALT" && KYV_REPRO_ALT_ROOT="$ALT" CARGO_ENCODED_RUSTFLAGS="$(bash "$REPO_ROOT/scripts/ci-rustflags.sh")" \
        cargo build --release --locked -p kyvelix --bin kyvelix \
        && cargo build --release --locked -p testkit --bins \
        && cargo build --release --locked -p fp --bin kyvelix-fp-lint )
    T=x86_64-unknown-linux-gnu/release
    python3 scripts/repro_diff.py "$REPO_ROOT/target/$T" "$ALT/target/$T" \
      kyvelix kyvelix-wpt kyvelix-gate-runner kyvelix-soak kyvelix-scrape kyvelix-replay \
      kyvelix-fp-lint \
      || fail "binaries differ — not reproducible (see the section report above)"
    echo "REPRODUCIBLE"
    ;;
  *) echo "usage: repro_check.sh [--check|--full]" >&2; exit 2 ;;
esac
