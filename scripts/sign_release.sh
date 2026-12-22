#!/usr/bin/env bash
# sign_release.sh [--check] [files...] — sign KYVELIX release artifacts.
#
# Signer preference:
#   1. cosign (keyless OIDC or KYVELIX_COSIGN_KEY)  — readme §11.1 "sign (cosign)"
#   2. gpg --detach-sign with KYVELIX_SIGNING_KEY (armored .asc per file)
#
# --check verifies signer tooling only (used by `make sign`); it exits 0 when at
# least one signer binary exists, 1 otherwise, printing the provisioning steps.
# Signing without a configured key exits 1 with the exact env var to set.
set -euo pipefail

CHECK=0
FILES=()
for a in "$@"; do
  case "$a" in
    --check) CHECK=1 ;;
    *) FILES+=("$a") ;;
  esac
done

if [ "$CHECK" = "1" ]; then
  echo "sign_release.sh --check: signer tooling"
  ok=0
  if command -v cosign >/dev/null 2>&1; then
    echo "  cosign: $(command -v cosign) ${KYVELIX_COSIGN_KEY:+key=$KYVELIX_COSIGN_KEY}${KYVELIX_COSIGN_KEY:+}"; ok=1
    [ -n "${KYVELIX_COSIGN_KEY:-}" ] || echo "  note: set KYVELIX_COSIGN_KEY or use keyless cosign sign-blob"
  else
    echo "  cosign: NOT installed (install: go install github.com/sigstore/cosign/v2@latest)"
  fi
  if command -v gpg >/dev/null 2>&1; then
    echo "  gpg: $(command -v gpg) ${KYVELIX_SIGNING_KEY:+key=$KYVELIX_SIGNING_KEY}"
    ok=1
    [ -n "${KYVELIX_SIGNING_KEY:-}" ] || echo "  note: set KYVELIX_SIGNING_KEY=<keyid> for gpg --detach-sign"
  else
    echo "  gpg: NOT installed"
  fi
  [ "$ok" = "1" ] || { echo "no signer available — provisioning: install cosign or gpg + set KYVELIX_COSIGN_KEY / KYVELIX_SIGNING_KEY"; exit 1; }
  echo "signer tooling present"
  exit 0
fi

[ "${#FILES[@]}" -gt 0 ] || { echo "usage: sign_release.sh [--check] <file>..." >&2; exit 2; }

for f in "${FILES[@]}"; do
  [ -f "$f" ] || { echo "missing file: $f" >&2; exit 2; }
  if command -v cosign >/dev/null 2>&1 && { [ -n "${KYVELIX_COSIGN_KEY:-}" ] || [ -n "${COSIGN_EXPERIMENTAL:-}" ]; }; then
    if [ -n "${KYVELIX_COSIGN_KEY:-}" ]; then
      cosign sign-blob --key "$KYVELIX_COSIGN_KEY" --output-signature "$f.sig" "$f"
    else
      cosign sign-blob --output-signature "$f.sig" "$f"
    fi
    echo "cosign: $f -> $f.sig"
  elif command -v gpg >/dev/null 2>&1 && [ -n "${KYVELIX_SIGNING_KEY:-}" ]; then
    gpg --detach-sign --armor --local-user "$KYVELIX_SIGNING_KEY" --output "$f.asc" "$f"
    echo "gpg: $f -> $f.asc"
  else
    echo "no usable signer: install cosign (set KYVELIX_COSIGN_KEY or COSIGN_EXPERIMENTAL=1) or gpg (set KYVELIX_SIGNING_KEY)" >&2
    exit 1
  fi
done
