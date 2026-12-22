#!/usr/bin/env bash
# validate_profiles.sh — bundled persona pack validation (make profiles,
# readme §11.1). Runs the fp crate's persona-generation + linter integration
# tests single-threaded (tokenizer OOM guard: --test-threads=1).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

echo "Validating bundled persona packs (fp integration tests)..."
cargo test -p fp --test integration_tests -- --test-threads=1
echo "Validating persona unit tests..."
cargo test -p fp --lib persona -- --test-threads=1
echo "Persona packs OK"
