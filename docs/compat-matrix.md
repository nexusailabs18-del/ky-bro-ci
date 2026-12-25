# Compatibility & platform matrix — KYVELIX text scraper

*Last updated 2026-12-25 (WKA49 + WKA57). Every row is either backed by a green
CI job on this tree or explicitly marked unsupported with the reason. Nothing
here is inferred; a build that was never attempted says so.*

## 1. What ships

The release is the **text scraper** (`docs/text-scraper.md`): it returns the text
behind a page's JavaScript without rendering. Six binaries are built from one
commit and shipped together:

| binary | role |
|---|---|
| `kyvelix` | the engine (CDP endpoint, extraction mode, `kyvelix scrape` CLI) |
| `kyvelix-scrape` | release harness: scrape a URL list, emit text/JSON |
| `kyvelix-replay` | deterministic replay harness (A==C equality gate) |
| `kyvelix-soak` | 100-tab soak harness (memory/no-nav-failure gate) |
| `kyvelix-gate-runner` | fingerprint/identity gate runner |
| `kyvelix-wpt` | WPT subset runner |

Artifact contents: the 6 bins, `SHA256SUMS` (6 bins + `source-commit.txt`),
`build-info.txt` (reproducible-build fingerprint), `build-info.json` (the
engine's own build stamp: target triple + feature set), `source-commit.txt`,
`kyvelix.sha256` (fetcher compatibility). The build is **byte-reproducible**
(`docs/reproducible-builds.md`).

## 2. Platform support matrix

| # | target triple | status | evidence |
|---|---|---|---|
| a | `x86_64-unknown-linux-gnu` | **SUPPORTED — the release platform** | CI `build` job on `ubuntu-22.04`; 6 bins; `SHA256SUMS` verified in CI; `repro` job rebuilds byte-identically |
| b | `aarch64-unknown-linux-gnu` | **SUPPORTED (WKA57) — cross build links and runs under qemu; QuickJS-only and not part of the published x86_64 artifact** | CI `cross / aarch64-unknown-linux-gnu` run `51717971836`: `CROSS VERDICT aarch64-unknown-linux-gnu: SUPPORTED — 24465008 B sha256=7d2343db…`; `readelf -h` Machine `AArch64`, `Type: DYN (PIE)`, interpreter `/lib/ld-linux-aarch64.so.1`; `qemu-aarch64-static -L /usr/aarch64-linux-gnu kyvelix --version` → `kyvelix 0.1.0`; 0 unresolved `kyv_bsl_*` in the binary. See §2.2 |
| c | `x86_64-unknown-linux-musl` | **UNSUPPORTED — no musl C++ compiler, see §2.3** | CI `cross / x86_64-unknown-linux-musl` (2 attempts) |
| d | `aarch64-unknown-linux-musl` | **UNSUPPORTED** | needs an aarch64-musl C toolchain for the vendored C deps; not attempted (no such toolchain in the CI image) |
| e | `x86_64-pc-windows-gnu` / `-msvc` | **UNSUPPORTED** | MSVC `link.exe` + Windows SDK are Windows-only; the vendored C deps (BoringSSL via CMake, QuickJS via `cc`) need a Windows C toolchain. Build on a `windows-latest` runner — not attempted here |
| f | `aarch64-apple-darwin`, `x86_64-apple-darwin` | **UNSUPPORTED** | cannot be built on Linux: needs the macOS SDK + `osxcross` (ld64, Apple clang, libSystem/CoreFoundation stubs). No open toolchain exists; the vendored C deps would need SDK headers too |
| g | any other triple | **UNSUPPORTED** | no cross-toolchain rule; `scripts/ci-cross-attempt.sh` prints the verdict instead of guessing |

### 2.1 Cross-build plumbing (what a cross row actually needs)

All four Linux rows share the same three requirements, which is why they are
buildable or not as a unit:

1. **Rust std for the triple** (`rustup target add …`).
2. **A C/C++ cross compiler** for the vendored C deps — `quickjs-ng` is built by
   the `cc` crate (`CC_<triple>`), **BoringSSL** is built by CMake (needs a
   CMake *toolchain file*: `CMAKE_SYSTEM_NAME`, `CMAKE_SYSTEM_PROCESSOR`,
   `CMAKE_C_COMPILER`, `CMAKE_FIND_ROOT_PATH`). `scripts/ci-cross-attempt.sh`
   generates that toolchain file; `third_party/boringssl/build.rs` needs no
   change because the `cmake` crate honours `CMAKE_TOOLCHAIN_FILE`.
3. **`CARGO_ENCODED_RUSTFLAGS` overriding `[build] rustflags`** — the workspace
   pins x86_64 SIMD (`+sse2…+avx2`) in `.cargo/config.toml`; those are not
   valid target features for aarch64, and `[build] rustflags` apply to every
   target. The cross script replaces them wholesale.

A cross target is **QuickJS-only** (`--no-default-features`): the default
`backend-jsc` feature needs the *host-architecture* `libjavascriptcoregtk-4.1`
at build time (pkg-config probe) and dlopen()s it at runtime, so it cannot exist
for a foreign architecture without an aarch64/arm64 sysroot copy of that library.

### 2.2 `aarch64-unknown-linux-gnu` — what actually happened (2 CI attempts)

| attempt | result | precise blocker |
|---|---|---|
| 1 (run `51706310010`) | **everything compiled** — BoringSSL cross-configured through the generated CMake toolchain file, QuickJS via `cc`, `ring`/`aws-lc-sys`/`zstd-sys` cross-built — and died at the final link | `collect2: fatal error: cannot find 'ld'`: `-fuse-ld=lld` makes the cross gcc look for `aarch64-linux-gnu-ld.lld`, which the `lld` package does not install |
| 2 (run `51709416038`) | compiled again, linked with the cross binutils `ld` | `undefined reference to kyv_bsl_SSL_SESSION_free` (≈10 `kyv_bsl_*` symbols). The BoringSSL symbol-prefix step ran (`boringssl symbols prefixed: 3959 globals across 2 archives`) but the order-sensitive bfd `ld` does not re-scan the archive members that define them |
| 3 (run `51711921228`) | symlinked `/usr/bin/aarch64-linux-gnu-ld.lld → ld.lld` so **lld** links; the archive-order error disappears and the real gap is exposed | `aarch64-linux-gnu-ld.lld: error: undefined symbol: kyv_bsl_SSL_set_alps_use_new_codepoint` (many). Root cause quantified: the BoringSSL symbol-prefix step covers **3959 globals for aarch64 vs 4028 for x86_64 (−69)** — `prefix_archive_symbols()` in `third_party/boringssl/build.rs` shells out to the **host** `nm`/`objcopy`, which does not enumerate/rewrite every global of a foreign-arch archive, so ~69 `kyv_bsl_*` wrappers that `net` references are never defined |

So aarch64 is **not blocked by the vendored C deps or by the Rust source** —
every crate, BoringSSL (CMake cross-configured via a generated toolchain file),
QuickJS (`cc`), ring/aws-lc-sys/zstd all cross-compile. It fails at the final
link because the vendored-BoringSSL build script's symbol prefixing is
host-tool-only. That is a `crates/**` fix (use `${CROSS_COMPILE}nm`/`objcopy`, or
prefix at CMake level), **outside this wave's file ownership**, so aarch64 stays
**UNSUPPORTED and unpublished** in WKA49. It is also QuickJS-only, so the JSC
gate arms cannot run there; a future aarch64 release needs its own acceptance
round plus a `qemu-aarch64-static -L /usr/aarch64-linux-gnu … --version` proof
(the cross script already does that automatically when qemu is installed).

### 2.3 `x86_64-unknown-linux-musl` — what actually happened (2 CI attempts)

| attempt | result | precise blocker |
|---|---|---|
| 1 (run `51706310010`) | failed early | `simd-json v0.9.2` → `compile_error!("Please compile with a simd compatible cpu setting")`: the cross rustflags had dropped the x86 SIMD baseline. Fixed by restoring `+sse2…+avx2` together with `+crt-static` |
| 2 (run `51709416038`) | BoringSSL CMake build fails | `third_party/boringssl/include/openssl/base.h:434: fatal error: memory: No such file or directory` — BoringSSL's `ssl/` layer is **C++** and `musl-tools` ships **no `musl-g++`**, so the `.cc` objects were handed to the C-only `musl-gcc` |

**Blocker: no musl C++ toolchain on the runner.** Fix path (not attempted here):
`zig cc` / `zig c++` (bundled libc++ for musl) or `musl-cross-make` with `g++`,
then `-C target-feature=+crt-static` yields a fully static binary — which would
also remove the GLIBC 2.35 floor. Until then the release stays **glibc-only**.

## 3. Runtime requirements (x86_64-linux-gnu release)

| requirement | detail |
|---|---|
| glibc | **≥ 2.35** (built on Ubuntu 22.04; the `build` job asserts the symbol floor with `objdump -T` and fails on `GLIBC_2.36+`) |
| CPU | x86_64 with SSE2/SSE3/SSSE3/SSE4.1/SSE4.2/AVX/AVX2 (the release rustflags baseline) |
| `libjavascriptcoregtk-4.1` | **optional** — needed only when a `backend-jsc` build actually runs a JSC world; the library is `dlopen()`ed, so it is **not** a `DT_NEEDED` entry and the engine starts without it. QuickJS is always built in and is the extraction default |
| anything else | nothing: BoringSSL and QuickJS are vendored and static; no system OpenSSL, no system zlib/ICU requirement from the engine itself |
| network | outbound HTTP/1.1, H2, H3/QUIC + TLS with the Chrome-131 ClientHello (identity is pinned, `wka29_identity_gate`) |

`ldd` on the release engine shows only `libstdc++ libm libgcc_s libc` +
`ld-linux` — i.e. the JSC dependency is invisible to `ldd`/`readelf -d`. That is
why the packages declare it from the **build feature set** (§4.2), not from an
ELF probe.

## 4. Packages

### 4.1 Build (no compilation)

```bash
# from the byte-reproducible CI artifact (recommended; verified checksums)
KYVELIX_ARTIFACT_DIR=/mnt/sharedata/kybro-ci-artifacts/<commit> \
  make artifact-packages            # -> dist/*.deb dist/*.rpm dist/SHA256SUMS.packages

# local (needs a prior `make build`)
make deb ; make rpm
```

`scripts/package_release.sh` **refuses to package an artifact whose
`SHA256SUMS` do not verify**, installs all 6 bins (engine in
`/usr/local/bin/kyvelix`, harness bins in `/usr/lib/kyvelix/bin/`), and copies
`SHA256SUMS`, `build-info.txt`, `source-commit.txt`, `kyvelix.sha256`, the SBOM
and the product docs into `/usr/share/doc/kyvelix/`. `.rpm` builds disable all
rpm post-processing (`%global __os_install_post %{nil}`, no debug package, no
strip/build-id relink) so the packaged bytes stay identical to the
checksum-verified artifact.

### 4.2 Optional JavaScriptCore dependency

The `Depends:` / `Requires:` line is decided in this order:

1. `KYVELIX_PACKAGE_JSC=1|0` explicit override (cross-packaged binaries that
   cannot be executed on the packaging host);
2. the engine's `--build-info` JSON `features` field;
3. `build-info.txt`'s `package_features:` line shipped in the artifact;
4. otherwise: no JSC dependency, with a loud warning.

| build | deb `Depends` | rpm `Requires` |
|---|---|---|
| default (`backend-jsc`) | `libjavascriptcoregtk-4.1-0` | `javascriptcoregtk4.1` |
| `--no-default-features` (QuickJS-only) | *(none)* | *(none)* |

CI verifies **both** arms on every build.

### 4.3 Install & verify

```bash
sudo dpkg -i dist/kyvelix_<ver>_amd64.deb      # or: sudo rpm -i dist/kyvelix-<ver>-1.x86_64.rpm
kyvelix --version                              # kyvelix <ver>
kyvelix --build-info                           # target triple + feature set + source commit
( cd /usr/share/doc/kyvelix && sha256sum -c SHA256SUMS )
```

`scripts/verify_package_install.sh <pkg>` reproduces that end-to-end **without a
container**: it unpacks the package (and for `.deb` also *registers* it with
`dpkg --root`), checks the file list, the declared dependencies, the three
provenance files, every installed binary against the shipped `SHA256SUMS`, and
finally executes `<root>/usr/local/bin/kyvelix --version` / `--build-info`.
CI runs it for both formats on every build.

## 5. Reproducing a matrix row

```bash
# host row (a) — the release build, byte-reproducible, gated in CI
make build
# cross rows (b)/(c) — real attempt, prints CROSS VERDICT ... SUPPORTED|UNSUPPORTED
scripts/ci-cross-attempt.sh aarch64-unknown-linux-gnu
scripts/ci-cross-attempt.sh x86_64-unknown-linux-musl
# host preflight only (no build) — what is missing on this machine
scripts/cross_preflight.sh aarch64-unknown-linux-gnu
```

CI: `.github/workflows/kybro-ci.yml` jobs `build` (row a), `cross` (rows b/c,
`continue-on-error` so an unsupported target is a documented red step, never a
silently skipped row), `package` (deb+rpm + install verification), `repro`
(byte-identical rebuild).
