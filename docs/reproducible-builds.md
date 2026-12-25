# Reproducible release builds (KYVELIX-WKA40)

A release artifact is only trustworthy if you can prove it came from the
commit it claims. KYVELIX therefore ships a **reproducibility gate**: CI builds
the same commit a second time, on a different runner, in a **different absolute
directory**, and fails the run if any of the six shipped binaries differs by a
single byte.

## Verify a downloaded artifact yourself

```bash
# 1. checksums (6 bins + the commit id)
sha256sum -c SHA256SUMS
# 2. the commit the binaries were built from
cat source-commit.txt
# 3. the build fingerprint (toolchain, lockfile, prelude blobs)
cat build-info.txt
# 4. what the binary itself reports
./kyvelix --build-info | python3 -m json.tool
```

`kyvelix.sha256` is the legacy bins-only checksum list (consumed by the CI
artifact fetcher); `SHA256SUMS` is the complete manifest and is the file to
sign (`scripts/sign_release.sh SHA256SUMS`).

## Reproduce the artifact from the commit

```bash
git clone https://github.com/nexusailabs18-del/ky-bro-ci && cd ky-bro-ci
git checkout "$(cat source-commit.txt)"
# same epoch the release used: the commit timestamp
export SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)
# same rustc flags (lld, SIMD baseline, path remapping)
export CARGO_ENCODED_RUSTFLAGS=$(bash scripts/ci-rustflags.sh)
cargo build --locked --release -p kyvelix --bin kyvelix
cargo build --locked --release -p testkit --bins
sha256sum -c SHA256SUMS      # from the artifact directory
```

Any directory works: absolute paths are remapped to `/kyvelix` (Rust) and
`/kyvelix` / `/kyvelix-build` (vendored C/C++), so the checkout location does
not leak into the binary. `scripts/repro_check.sh --full` runs the same
two-build comparison locally.

## What made builds non-reproducible, and the fix

Diagnosed by building the same commit twice in CI and diffing the ELF
section-by-section (`scripts/repro_diff.py`).

| # | Nondeterminism | Effect | Fix |
|---|---|---|---|
| 1 | BoringSSL `__FILE__` (`ssl/*.cc`, `crypto/**`) baked into `.rodata` — 180 absolute paths in the engine binary | rebuild in another directory → different `.rodata` | `-ffile-prefix-map` / `-fmacro-prefix-map` / `-fdebug-prefix-map` on the CMake build (`third_party/boringssl/build.rs`) → `/kyvelix` |
| 2 | Vendored QuickJS C sources (same mechanism) | same | same flags via `cc` (`third_party/quickjs-ng/build.rs`) |
| 3 | Dependency registry paths in panic `Location` strings — 414 absolute paths in the engine, ~150 in each testkit bin | rebuild with a different `CARGO_HOME` → different `.rodata` | `--remap-path-prefix=$CARGO_HOME=/cargo` |
| 4 | Checkout path in rustc diagnostics/panic locations | rebuild at another path → different bytes | `--remap-path-prefix=<checkout>=/kyvelix` |
| 5 | `SOURCE_DATE_EPOCH` never set in CI (fell back to the built-in default `1735689600`) | no timestamp in the ELF, but `--build-info` lied about the build date and the reproducible-builds plumbing was unused | CI exports `SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)` — derived from the commit, identical for every builder |
| 6 | `.note.gnu.build-id` inherited from the linker default | follows the content, but the default can be a random UUID with other linkers | explicit `-Wl,--build-id=sha1` (content-derived) |
| 7 | `rust-toolchain.toml` said `channel = "stable"` | a runner image refresh silently changes codegen (and the artifact is no longer rebuildable) | pinned to `1.100.1` + a CI step that fails if `rustc -vV` release drifts from the pin |

Audited and found **already deterministic** (no change needed): `kyvelix/build.rs`
build stamp (no wall clock, sorted feature list, values only — never paths);
`cdp/build.rs` prelude blobs (`zstd -19` single-shot, deterministic, and the
split artifact is checked in); the BoringSSL symbol-prefix `objcopy` map (written
in `nm` archive order, never iterated from a `HashSet`); `cc`/CMake object order;
`codegen-units = 1` + `lto = "fat"`; `--locked` dependency resolution.

## CI cost

The `repro` job is a second full release build (≈12–13 min on `ubuntu-22.04`,
the same as the `build` job) and runs **after** `build` because it compares
against the artifact that job uploaded. It runs in `build_only` dispatch mode
too, so a release verification costs one extra runner-minutes-block, not a
second test matrix. Total build path: ~13 min (`build`) + ~13 min (`repro`).
