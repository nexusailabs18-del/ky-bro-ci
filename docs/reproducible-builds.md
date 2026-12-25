# Reproducible release builds (KYVELIX-WKA40)

A release artifact is only trustworthy if you can prove it came from the
commit it claims. KYVELIX therefore ships a **reproducibility gate**: CI builds
the same commit a second time, on a different runner, in a **different absolute
directory**, and fails the run if any of the seven shipped binaries differs by a
single byte.

## Verify a downloaded artifact yourself

```bash
# 1. checksums (7 bins + the commit id)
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
cargo build --locked --release -p fp --bin kyvelix-fp-lint
sha256sum -c SHA256SUMS      # from the artifact directory
```

Any directory works: absolute paths are remapped to `/kyvelix` (Rust) and
`/kyvelix` / `/kyvelix-build` (vendored C/C++), so the checkout location does
not leak into the binary. `scripts/repro_check.sh --full` runs the same
two-build comparison locally.

## What made builds non-reproducible, and the fix

Diagnosed by building the same commit twice in CI and diffing the ELF
section-by-section (`scripts/repro_diff.py`). **Measured** on commit
`49e62953…`: the engine differed, the 5 testkit bins did not.

| # | Nondeterminism | Effect | Fix |
|---|---|---|---|
| 1 | BoringSSL `__FILE__` (`ssl/*.cc`, `crypto/**`) baked into `.rodata` — **180** absolute paths, e.g. `/home/runner/work/ky-bro-ci/ky-bro-ci/third_party/boringssl/crypto/asn1/a_int.c` vs `/tmp/rebuild/third_party/...` | `.rodata` grows/shrinks → every section address shifts → `.text`, `.eh_frame`, `.gcc_except_table`, `.rela.dyn`, `.data.rel.ro`, `.dynamic`, `.got.plt`, `.note.gnu.build-id` all differ (4,096 B size delta) | `-ffile-prefix-map` / `-fmacro-prefix-map` / `-fdebug-prefix-map` on the CMake build (`third_party/boringssl/build.rs`) → `/kyvelix` |
| 2 | Vendored QuickJS C sources (same mechanism) | same class | same flags via `cc` (`third_party/quickjs-ng/build.rs`) |
| 3 | Dependency registry paths in panic `Location` strings — **414** in the engine, ~150 per testkit bin | rebuild with a different `CARGO_HOME` → different `.rodata` (equal in CI, where `CARGO_HOME` is fixed, so it did not show up in the CI diff) | `--remap-path-prefix=$CARGO_HOME=/cargo` |
| 4 | Checkout path in rustc diagnostics/panic locations | rebuild at another path → different bytes | `--remap-path-prefix=<checkout>=/kyvelix` |
| 5 | `SOURCE_DATE_EPOCH` never set in CI (fell back to the built-in default `1735689600`) | no ELF timestamp, but `--build-info` reported a fake build date and the reproducible-builds plumbing was dead | CI exports `SOURCE_DATE_EPOCH=$(git log -1 --format=%ct)` — derived from the commit, identical for every builder |
| 6 | `.note.gnu.build-id` inherited from the linker default | content-derived here, but the default can be a random UUID with other linkers | explicit `-Wl,--build-id=sha1` |
| 7 | `rust-toolchain.toml` said `channel = "stable"` | a runner image refresh silently changes codegen and the artifact stops being rebuildable | pinned to `1.100.1` + a CI step that fails if `rustc -vV` release drifts from the pin |

Audited and found **already deterministic** (no change needed): `kyvelix/build.rs`
build stamp (no wall clock, sorted feature list, values only — never paths);
`cdp/build.rs` prelude blobs (`zstd -19` single-shot, deterministic, and the
split artifact is checked in); the BoringSSL symbol-prefix `objcopy` map (written
in `nm` archive order, never iterated from a `HashSet`); `cc`/CMake object order;
`codegen-units = 1` + `lto = "fat"`; `--locked` dependency resolution.

## CI cost

The `repro` job is a second full release build and runs **after** `build`
because it compares against the artifact that job uploaded. It runs in
`build_only` dispatch mode too, so a release verification costs one extra
runner-minutes block, not a second test matrix.

Measured on run `51699904677` (`ubuntu-22.04`, 6 bins) and re-measured on
run `51743848794` (7 bins, WKA68):

| job | 6 bins (`51699904677`) | 7 bins (`51743848794`) | delta |
|---|---|---|---|
| `build` (engine + harness bins + `kyvelix-fp-lint`) | 11 m 59 s | 13 m 13 s | +1 m 14 s |
| `repro` (rebuild at `/tmp/rebuild` + section compare) | 8 m 59 s | 9 m 18 s | +19 s |
| `package` (.deb + .rpm + install verification) | ~40 s | 43 s | — |
| **release build path total** | **≈ 21 min** | **≈ 23 min** | **+1 m 33 s** |

The 7th bin costs **785,832 B (767 KiB, +2.9 % of the engine)** in the artifact
and **≈ 1.5 runner-minutes** per release build; the engine binary is unchanged
by it (separate `cargo build -p fp --bin kyvelix-fp-lint` invocation, so the
engine's feature resolution and the six older bins are byte-identical to a
build without it — verified across runs `51741841263` and `51743848794`).

## Verified

Commit `d64899de7aa2b391d301fd693852d52facf4cdea`, run `51699904677`:

```
match kyvelix             4e7250b46ffea1265506311cb68fcbc68891e97cd4c4dd20e561d66378286162
match kyvelix-wpt         fb3f6a5d37321d6b29c78e74836c98853f6cfa7a27cb17639d1468fbb3382b47
match kyvelix-gate-runner b8bee675870d9eb03b9e4973282cb6562f2c59e012996406d3abfb69b1ac3bbf
match kyvelix-soak        6c083f053886d1ee9b8e008ae81572c9e303f6babaf971666aada0bed7729bfb
match kyvelix-scrape      aa3c9aa360de1c95c98e5a150f28107cc95a47b158300ff801ae96b9cbca1348
match kyvelix-replay      322c13221e0b91e57243fe27f4e389915223665aeeab3c69e731ff8832312d6d
REPRO OK: all shipped binaries rebuilt byte-identically
BUILD FINGERPRINTS IDENTICAL (toolchain, lockfile, prelude blobs)
```

Engine: 26,790,440 B; `source_date_epoch` 1798161136 (2026-12-25T01:12:16Z,
the commit timestamp); 0 absolute build paths left in any binary (the 180
BoringSSL paths now read `/kyvelix/third_party/...`, registry paths
`/cargo/registry/...`).

7-bin verification (WKA68), commit `4b0d832d2f2c327efe202b9fc1c31a2b710a5f59`,
run `51743848794` — includes `kyvelix-fp-lint`, the M6 linter:

```
match kyvelix             db430da57d33152f8ff847851139af3d4989cca9093d06e79874e3141304ec37
match kyvelix-wpt         9bc19ba0cff4566faa42d72e001a4bc2b58d4233b195a6accb212de8706d2844
match kyvelix-gate-runner b011d94201caaae0b4bd89dd5c153cee75977645c25c4ef6ac9e4be00363a205
match kyvelix-soak        1f7754dfe65dd03824a0c3ec5884b1b05aa2f1d0feffce49541ac7792f046eaa
match kyvelix-scrape      f10600404a02b123f30fb56683e58c99faff47ecf683d35dfa35432a8290462d
match kyvelix-replay      6de20acba84ab8568dbb0fb0e9e642cb6e401c67546e029c1462afdc09cdd527
match kyvelix-fp-lint     4d1c3d52ca466d2acee086ccd850f4a0be54944f7f4c28f51e013eda2461ea6c
REPRO OK: all shipped binaries rebuilt byte-identically
BUILD FINGERPRINTS IDENTICAL (toolchain, lockfile, prelude blobs)
```

**Scope of the claim:** reproducible for a given commit with the pinned
toolchain (`1.100.1`), the pinned `Cargo.lock`, and the `ubuntu-22.04` runner
image (glibc 2.35 / GCC 11.4 / LLD 23.1.5). A different image or toolchain
changes codegen — which is exactly what the toolchain pin and its CI assertion
are there to catch.
