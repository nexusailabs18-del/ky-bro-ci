# KYVELIX Release Status (Wave C — 2026-12-22)

Release freeze is in progress (FINAL-PLAN-20261222.md). The merged final release
report now lives at `/mnt/sharedata/worktrack/w613a-final-release.md` (W605A
structure + W606A/W607A/W608A/W609A/W611A results). It is finalized as
`wFIN-final-report.md` by the Wave C verification agent after the W612A rebuild
that folds in the W611A cdp fixes (new pin pending).

## Latest verified state (central pin `1adeb331…`, pre-W611A build)
- **Engine pin:** `1adeb3317a2c6e240b555dc2c10a3b83a5b64e5b4543faafe0c7846aed476e93`, 24,712,968 B (23.6 MiB), mtime 2026-12-22 08:57:44 UTC. **W611A cdp edits are newer than this pin → new pin pending W612A.** (Last pins: W577A `e67316ab…`, W588A `15655909…`, W557A `e9ff9128…`.)
- **Gates:** **7/7 PASS** (W606A — m3-playwright 1.3 s, puppeteer 4.2 s, selenium 4.4 s, har 24.3 s, fp-gate 7.8 s, ja4-gate 555.1 s; bench-gate isolated rerun PASS cold 12.38 ms / RTT p50 0.156 p99 0.408 ms / blank RSS 9 MB).
- **WPT:** W525A latest full 1572P / 75F / 121KF / 4REG of 1772 (baseline 1548/88/123/13); `.dat` 1945/1945. 2 carried REG (window-extends-event-target, request-reset-attributes) **fixed in-tree + verified Pass 3/3** (W601A) ⇒ 0 expected. W607A full run pending on old pin; new-pin run pending W612A. W577A subsets dom/events 169P/0F/0REG, css 257P/5F/0REG, fetch 341P/59F/0REG.
- **Soak 100 tabs (W606A):** QuickJS 626.6 MB (6.3 MB/tab, 129.5 s), JSC 1159.2 MB (12.33 MB/tab, 266.6 s), 0 nav failures, PASS ≤2 GB.
- **TTE (W609A central pin):** QJS example/HN 13.17/23.18 ms; JSC 77.43/115.89 ms. (W606A real-network run inflated: QJS 2011/4170 ms, JSC 815/2585 ms — host-load, not a gate.) W537A QJS scripted 132.8 ms; W549A Next.js 934.5 ms, GitHub 329.9 ms.
- **Startup/memory (W609A):** `--version` 3.36 ms, CDP-ready 6.27–8.55 ms, first-tab 111.9 ms, blank-tab 25.45 MB QJS / 83.2 MB JSC, VmSize 235,736 kB; binary 23.6 MiB.
- **Compat:** extraction + default puppeteer 34/35 (known `$eval`); selenium 14/14; replay A==C identical (18/18); probes 576/576 DIFF 0 (W608A).
- **Jobs/sec (W608A, contended):** pool QJS 9.48 vs Chrome 8.10–9.34; single QJS 3.63 vs 2.17; static20 QJS 450.5 ms (load-inflated). JSC 100-tab pool >2 GB under load — re-verify idle.
- **W611A fixes (source, cargo check green):** async host bridge wired, native-DOM kid cache + `ClearChildren`, computed-style `link_memo` + sheet cache 6→12, `document.write`/`writeln`/`open`/`close`. New pin pending W612A.
- **Tests:** jsrt 345/415, dom 287, css 177, layout 248/1I, fp 104/107, net 1022, stor 157, cdp 242, kyvelix 34 — 0 failed; testkit last green W551A 376.

## Pending before freeze
W612A rebuild folding in the W611A cdp fixes → new pin, then full WPT + 7/7 gates
+ soak + replay + probe + puppeteer + startup/TTE/jobs on the new sha256
(placeholders in `w613a-final-release.md` §0–§12); confirm carried-REG = 0;
record final sha256; docs sync; then STOP.

## Reproducible builds — KYVELIX-WKA40 (2026-12-25)

Rebuilds were **not** byte-reproducible. Fixed and now gated in CI; see
`docs/reproducible-builds.md` for the verification procedure.

- **Cause (measured, not guessed):** the engine binary embedded **180 absolute
  BoringSSL `__FILE__` paths** (`third_party/boringssl/**` compiled by CMake from
  an absolute path). A rebuild in another directory changed `.rodata`, which
  shifted every section address and cascaded into `.text`, `.eh_frame`,
  `.gcc_except_table`, `.rela.dyn`, `.data.rel.ro`, `.dynamic`, `.got.plt` and
  `.note.gnu.build-id` — 4,096 B size delta. Dependency registry paths (414 in
  the engine) and the unset `SOURCE_DATE_EPOCH` were secondary risks.
  The 5 testkit bins (no BoringSSL) were already byte-identical.
- **Fixes:** `-ffile-prefix-map`/`-fmacro-prefix-map`/`-fdebug-prefix-map` on
  the vendored CMake + `cc` builds (→ `/kyvelix`, `/kyvelix-build`);
  `--remap-path-prefix` for the checkout and `$CARGO_HOME` (→ `/kyvelix`,
  `/cargo`) via `scripts/ci-rustflags.sh`; `SOURCE_DATE_EPOCH=$(git log -1
  --format=%ct)`; explicit `-Wl,--build-id=sha1`; `rust-toolchain.toml` pinned to
  **1.100.1** with a CI drift assert.
- **Verified:** CI run `51699904677` on commit `d64899de…` — `build` (checkout
  `/home/runner/work/...`) and `repro` (rebuild at `/tmp/rebuild`, different
  runner) produced **byte-identical** `kyvelix` `4e7250b4…286162`
  (26,790,440 B) plus all 5 testkit bins; build fingerprints (rustc 1.100.1 /
  LLVM 23.1.5, lockfile, prelude blobs) identical.
- **Cost:** `repro` job ≈ **+9 min** (7.5 min rebuild) after the 12 min `build`;
  build path total ≈ 21 min. Runs in `build_only` dispatch mode.
- **Manifest:** artifact now carries `SHA256SUMS` (7 bins + `source-commit.txt`,
  `sha256sum -c` verified in CI) and `build-info.txt`; `kyvelix.sha256` kept for
  the artifact fetcher.

## Packaging, checksums & platform matrix — KYVELIX-WKA49 (2026-12-25)

The release ships **7 bins** (engine + `kyvelix-scrape` / `-replay` / `-soak` /
`-gate-runner` / `-wpt` / `-fp-lint`) as a byte-reproducible artifact from `ubuntu-22.04`
(GLIBC floor **2.35**) with `SHA256SUMS`, `build-info.txt`, `build-info.json`
and `source-commit.txt`. Full platform detail: **`docs/compat-matrix.md`**.

- **Packages off the artifact (no compilation):**
  `KYVELIX_ARTIFACT_DIR=<artifact> make artifact-packages` → `.deb` + `.rpm` +
  `SHA256SUMS.packages`. `scripts/package_release.sh` **verifies the artifact's
  `SHA256SUMS` first** and refuses to package a mismatch; all 7 bins are
  installed (engine `/usr/local/bin/kyvelix`, harness bins
  `/usr/lib/kyvelix/bin/`); `SHA256SUMS`, `build-info.txt`, `source-commit.txt`,
  the SBOM and the product docs travel inside `/usr/share/doc/kyvelix/`. The
  `.rpm` disables every rpm post-processing step (`__os_install_post`,
  debuginfo, strip/build-id relink) so packaged bytes == artifact bytes.
- **JSC dependency is declared from the feature set, not from ELF:** the backend
  `dlopen()`s `libjavascriptcoregtk-4.1`, so `ldd`/`readelf -d` cannot see it.
  Detection order: `KYVELIX_PACKAGE_JSC=1|0` → `kyvelix --build-info` features →
  `build-info.txt` `package_features:` → no dependency (warn). `backend-jsc`
  builds get `Depends: libjavascriptcoregtk-4.1-0` / `Requires:
  javascriptcoregtk4.1`; `--no-default-features` builds get none. CI checks
  **both** arms.
- **CI evidence (build-only dispatch):** run `51709416038` — `build` success,
  `repro` **success** (byte-identical rebuild, fingerprint diff identical),
  `package` **success** (deb + rpm built from the artifact, both install-verified
  in a throw-away root, JSC dependency checked both ways); `cross` attempts in
  `51706310010` / `51709416038` / `51711921228` (see the matrix above).
- **Install verification:** `scripts/verify_package_install.sh <pkg>` unpacks
  (and for `.deb` dpkg-registers into a throw-away root), checks the file list,
  dependencies, provenance files, every installed binary against the shipped
  `SHA256SUMS`, then runs the installed `kyvelix --version` / `--build-info`.
  Locally verified on the WKA40 pin (`d64899de…`, engine `4e7250b4…`): deb
  11,660,504 B / rpm 19,439,445 B, **VERIFY PASS** for both.
- **Platform matrix (honest, per row):** (a) `x86_64-unknown-linux-gnu` —
  SUPPORTED, the release platform (CI `build` + `repro` + `package` green);
  (b) `aarch64-unknown-linux-gnu` — **UNSUPPORTED in WKA49**, 3 CI attempts:
  everything (BoringSSL, QuickJS, ring, aws-lc-sys, zstd, all crates)
  cross-compiles, the final link fails on `kyv_bsl_*` because the vendored
  BoringSSL prefix step enumerates **3959 globals for aarch64 vs 4028 for
  x86_64** using the *host* `nm`/`objcopy` (`third_party/boringssl/build.rs`) —
  a `crates/**` fix, not a packaging one; (c) `x86_64-unknown-linux-musl` —
  **UNSUPPORTED**: `musl-tools` ships no `musl-g++` and BoringSSL's `ssl/` layer
  is C++ (`base.h:434: fatal error: memory: No such file or directory`); fix
  path is `zig cc`/`zig c++` or musl-cross-make; (d) darwin — **UNSUPPORTED on
  Linux** (needs macOS SDK + osxcross); (e) windows — **UNSUPPORTED here**
  (MSVC/SDK are Windows-only). Cross rows are QuickJS-only: `backend-jsc`
  links/probes the *host-arch* JavaScriptCoreGTK.
- **Docs refreshed for the current product** (text scraper, 7 bins, no
  rendering): `docs/compat-matrix.md` replaces the stale pre-pivot matrix.
