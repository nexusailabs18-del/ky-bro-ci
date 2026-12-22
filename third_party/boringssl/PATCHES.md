# Vendoring patches — `third_party/boringssl`

Upstream: **BoringSSL**, `chromium-stable` branch, commit
`ed22bbb42a36ba6878a2e68b34d43036c221e763` (Sat Dec 14 2024, the last commit on
the branch before it was deprecated in Jul 2025 — this is the BoringSSL that
shipped in **Chrome 131**, KYVELIX's pinned Chrome-for-Testing target).

Source: <https://boringssl.googlesource.com/boringssl>

## What was pruned

Only the build inputs for `libssl.a` / `libcrypto.a` are vendored. Removed:

| Path | Size | Why |
|---|---|---|
| `build/` | — | build output, never vendored |
| `fuzz/`, `rust/`, `docs/` | ~17 MB | fuzzers / Rust bindings / docs |
| `third_party/googletest` | 4.5 MB | unit-test framework |
| `third_party/wycheproof_testvectors` | 45 MB | test vectors |
| `ssl/test`, `pki/testdata`, `crypto/*/test` | ~22 MB | unit-test sources + data |
| `*_test.cc`, `*unittest*` | — | unit-test sources |

Vendored tree: **67 MB / 1359 files**.

## What was patched

`CMakeLists.txt` — the unit-test targets are guarded behind a new
`BORINGSSL_KYVELIX_TESTS` option (default `OFF`), because the vendored tree
ships without the test sources they reference:

1. the `boringssl_gtest` library definition (needs `third_party/googletest`),
2. `add_subdirectory(ssl/test)`,
3. the `test_support_lib` library and the `urandom_test` / `crypto_test` /
   `ssl_test` / `decrepit_test` / `pki_test` executables,
4. the `copy_post_build(...)` calls for those test targets,
5. the `set_target_properties(... pki pki_test ...)` block,
6. the `run_tests` custom target (references `bssl_shim` / `handshaker`).

No library source, header, or `gen/sources.cmake` file is modified — the
`crypto`, `ssl`, `pki`, `bcm` and `decrepit` build inputs are byte-identical to
upstream.

## Build

`build.rs` configures with CMake (Release, static, `-fPIC -g0 -Wno-error`) and
builds only the `ssl` target, which pulls in `crypto`/`pki`/`bcm`/`decrepit`.
Requires `cmake` (+ `ninja` when available) on the build host; **Go is not
required** (it is only needed for FIPS builds, symbol prefixing and tests —
see `cmake/go.cmake`).
