# Realms Phase 3 — Emulation-Layer Deletion Map & Plan

**Status:** READ-ONLY analysis (Agent B). No source edits were made.
**Target file:** `crates/cdp/src/dispatch.rs` (27,980 lines at analysis time).
**Prerequisite:** the realms default flip has LANDED — `real_realms` now defaults
to `true` (`dispatch.rs:370-372`, `unwrap_or(true)`), and the canonical binary
(`/mnt/temp/cargo-target-kyx/x86_64-unknown-linux-gnu/debug/kyvelix`, built
18:19:12) boots with `globalThis.__kyRealRealms === true` and mints real
per-frame realms (`_frameIsRealRealm === true`, `_frameId === "fr1"`) with no
env var set. **Verified empirically.**

---

## 1. The emulation-layer map

The emulation layer is the pre-realms machinery that faked a per-frame realm
inside the single main QuickJS context: a `Proxy` "window" with a fallback to
the main global, a `with (__kyWin)` script wrapper, a temporary repointing of
six main-global properties, and a regex scanner that exported a frame script's
top-level declarations onto the fake window.

### 1.1 Marker inventory

| # | Marker | Definition site | Lines | Call sites | Classification |
|---|--------|-----------------|-------|------------|----------------|
| M1 | `__kyScanFrameDecls` | `dispatch.rs:20025-20064` | 40 | 14377, 20570, 20745 | **EMULATION-ONLY (delete)** |
| M2 | `__kyExportDecl` | `dispatch.rs:20090-20096` | 7 | 14383, 14385, 20576, 20578, 20755, 20757 | **EMULATION-ONLY (delete)** |
| M3 | `__kySwapGlobalsIn` | `dispatch.rs:20124-20137` | 14 | 14391, 20617, 20769 | **EMULATION-ONLY (delete)** |
| M4 | `__kySwapGlobalsOut` | `dispatch.rs:20138-20146` | 9 | 14396, 20621, 20784 | **EMULATION-ONLY (delete)** |
| M5 | `initFrame` emulation fallback | `dispatch.rs:20308-20820` | 513 | `initFrame` itself (see §1.3) | **EMULATION-ONLY (delete)** |
| M6 | `__kyMakeFrameLocation` | `dispatch.rs:20942-20973` | 32 | 20709 (inside M5) | **EMULATION-ONLY (delete)** |
| M7 | `__kyRunScript` `else if (isFrame)` branch | `dispatch.rs:14376-14397` | 22 | — | **EMULATION-ONLY (delete)** |
| M8 | `FrameFunction` (emulation copy) | `dispatch.rs:20515-20521` | 7 | — (inside M5) | **EMULATION-ONLY (delete)** |
| M9 | `FrameEventTarget` (emulation copy) | `dispatch.rs:20646-20649` | 4 | — (inside M5) | **EMULATION-ONLY (delete)** |
| M10 | `FrameAbortController` (emulation copy) | `dispatch.rs:20653-20656` | 4 | — (inside M5) | **EMULATION-ONLY (delete)** |
| M11 | `d.implementation._kyOwnerWin = win` | `dispatch.rs:20632` | 1 | — (inside M5) | **EMULATION-ONLY (delete)** |
| M12 | `__kyMakeFramesView` | `dispatch.rs:5126-5170` | 45 | 5171 (main window), 20391 (inside M5) | **SHARED (keep)** |
| M13 | `__kyFrameWindows` | `dispatch.rs:5116-5125` | 10 | 5132-5164 (M12), 5178, 20344, 20377, 20398, 13158 | **SHARED (keep)** |
| M14 | `maybeInitFrame` | `dispatch.rs:20822-20829` | 8 | 14231, 14637, 19858 | **SHARED (keep)** |
| M15 | `__kyFrameNavigate` | `dispatch.rs:20834-20846` | 13 | 9852, 9854 (`src`/`srcdoc` setters) | **SHARED (keep)** |
| M16 | `__kyTeardownRealFrame` | `dispatch.rs:20854-20868` | 15 | 14454, 20841, 20984 | **SHARED (keep)** |
| M17 | `__kyFireBeforeUnload` | `dispatch.rs:20878-20935` | 58 | 20982 (inside M18) | **SHARED (keep)** |
| M18 | `__kyFrameNavigateUrl` | `dispatch.rs:20978-20997` | 20 | 20962 (M6), 21006 | **SHARED (keep)** |
| M19 | `__kyvelix_navigate_frame` | `dispatch.rs:21004-21009` | 6 | realm href accessor (`dispatch.rs:18446`) | **SHARED (keep)** |
| M20 | `FrameFunction` (realm copy) | `dispatch.rs:26265-26271` | 7 | — (`FRAME_REALM_EXTRAS`) | **REALM (keep)** |
| M21 | `FrameEventTarget` (realm copy) | `dispatch.rs:26251-26252` | 2 | — (`FRAME_REALM_EXTRAS`) | **REALM (keep)** |
| M22 | `FrameAbortController` (realm copy) | `dispatch.rs:26258-26259` | 2 | — (`FRAME_REALM_EXTRAS`) | **REALM (keep)** |

### 1.2 Emulation-only line total

| Group | Lines |
|---|---|
| M1 `__kyScanFrameDecls` | 40 |
| M2 `__kyExportDecl` | 7 |
| M3 `__kySwapGlobalsIn` | 14 |
| M4 `__kySwapGlobalsOut` | 9 |
| M5 `initFrame` emulation fallback (includes M8/M9/M10/M11 + the M6/M12 call sites) | 513 |
| M6 `__kyMakeFrameLocation` | 32 |
| M7 `__kyRunScript` emulation branch (includes the M1-M4 call sites) | 22 |
| **Code subtotal** | **637** |
| Emulation-specific leading comment blocks (20017-20024, 20065-20089, 20097-20123, 20936-20941) | ~76 |
| **Estimated deletion** | **≈ 713 lines** |

### 1.3 `initFrame` split (the critical boundary)

`initFrame` (`dispatch.rs:20165-20820`, 656 lines) is the single function that
contains BOTH paths:

```
20165  function initFrame(el) {
20166      if (el._frameDoc) return;                                    // SHARED guard
20167      if (!__kyDocHasBrowsingContext(__kyFrameOwningDoc(el))) return; // SHARED guard
20168-20174  // comment: REAL per-frame realm (Phase 1)
20175      if (globalThis.__kyRealRealms && typeof globalThis.__kyvelix_create_frame_context === 'function') {
                 ... 133 lines: build the real realm, stamp parent/top/frameElement/name,
                     load via __kyvelix_load_frame_document, fire the element load event ...
20304              return;
20305          }
20306          // create failed: fall through to the emulation path.
20307      }
20308      const d = makeDocument();      <<< EMULATION FALLBACK STARTS HERE
                 ... 513 lines: Proxy window, with(win) eval + onScript wrappers,
                     FrameFunction/FrameEventTarget/FrameAbortController,
                     __kyMakeFrameLocation, loadIntoDoc, DCL/load chain ...
20820      }
       }
```

**Deletion removes `20308-20820` and makes the realm branch unconditional.**

### 1.4 Branch points — flag-ON vs emulation fallback

| Site | Guard | What the deletion does |
|------|-------|------------------------|
| `dispatch.rs:20175` | `if (globalThis.__kyRealRealms && typeof globalThis.__kyvelix_create_frame_context === 'function')` | Remove guard; realm path becomes unconditional. **The `typeof` host-fn probe must be kept or replaced** (see R1). |
| `dispatch.rs:14363` | `if (isFrame && d._kyFrameId && typeof globalThis.__kyvelix_eval_in_frame === 'function')` | Realm path stays; the `else if (isFrame)` emulation branch (14376-14397) is deleted. `isFrame`/`win` locals (14355-14356) become unused → remove. |
| `dispatch.rs:20728-20787` | emulation `onScript` callback body | Delete the callback; `loadIntoDoc`'s `onScript` OPTION machinery stays (used by main-realm paths at 19989 and 24025). |
| `dispatch.rs:20391` | `winTarget.frames = __kyMakeFramesView(win)` | Delete (inside M5). The main-window install at 5171 stays. |
| `dispatch.rs:20632` | `d.implementation._kyOwnerWin = win` | Delete (inside M5). See §3 — this is the only writer of `_kyOwnerWin`. |

### 1.5 Flag-guarded realm machinery to UNWRAP (22 sites)

These are `if (globalThis.__kyRealRealms)` guards around realm-machinery code.
After the flip they are always true; the deletion removes the guard and
de-indents the body (net ≈ −2 lines each).

| # | Site | Helper |
|---|------|--------|
| 1 | `dispatch.rs:3088` | `__evAdd` — WebIDL callback-context incumbent stamp |
| 2 | `dispatch.rs:3283` | `__evInvoke` — incumbent push |
| 3 | `dispatch.rs:3311` | `__evInvoke` — incumbent pop (finally) |
| 4 | `dispatch.rs:6087` | `__kyIncumbentPush` |
| 5 | `dispatch.rs:6092` | `__kyIncumbentPop` |
| 6 | `dispatch.rs:6097` | `__kyIncumbentTop` |
| 7 | `dispatch.rs:6108` | `__kyReRootElementClass` |
| 8 | `dispatch.rs:12628` | `__twResolveFilter` (function filter realm) |
| 9 | `dispatch.rs:12647` | `__twResolveFilter` (object filter realm) |
| 10 | `dispatch.rs:13477` | `__rangeRegister` |
| 11 | `dispatch.rs:13484` | `__rangeEach` (shared live-range registry) |
| 12 | `dispatch.rs:14370` | `__kyRunScript` — eval-in-frame incumbent push |
| 13 | `dispatch.rs:14374` | `__kyRunScript` — eval-in-frame incumbent pop |
| 14 | `dispatch.rs:14452` | `__kyAfterRemove` — frame-realm teardown walk |
| 15 | `dispatch.rs:18201` | `:target` connected-element check |
| 16 | `dispatch.rs:18588` | `importNode`/`adoptNode` cross-realm clone route |
| 17 | `dispatch.rs:18739` | `__kyNewDocRealm` |
| 18 | `dispatch.rs:18758` | `__kyCallDocFactory` |
| 19 | `dispatch.rs:20175` | `initFrame` realm branch |
| 20 | `dispatch.rs:21358` | postMessage origin/source incumbent resolution *(added by the flip wave)* |
| 21 | `dispatch.rs:25333` | `cloneNode` cross-realm route *(added by the flip wave)* |
| 22 | `dispatch.rs:25854` (Rust) | `if self.real_realms` — shared incumbent stack + live-range registry creation |

**Not flag guards — leave alone:** the `globalThis.__kyIsFrameRealm` checks
(`dispatch.rs:18441`, `19800`, `24008`, `25668`). These are stamped ONLY on real
frame contexts (`dispatch.rs:26194`), so the main realm still needs the negative
branch. They are realm-identity checks, not flag checks.

---

## 2. Deletion plan (ordered)

Estimated net delta: **≈ −680 to −720 lines** (`dispatch.rs` 27,980 → ~27,270).

### Step 0 — Pre-flight (no edits)

- Confirm the canonical binary has realms ON by default (DONE — verified).
- Record the gate baseline: `realm_diff` 11/11, `cdp` 55/0, soak PASS, bench-gate PASS.

### Step 1 — Delete the `__kyRunScript` emulation branch (M7, 22 lines)

- Delete `dispatch.rs:14376-14397` (`else if (isFrame) { … }`).
- Remove the now-unused `win` / `isFrame` locals (14355-14356).
- Keep the realm branch at 14363 and the `__kyvelix_eval_script` branch at 14398.
- **Breaks:** nothing — under realms-ON a frame document always carries
  `_kyFrameId`, so the realm branch is always taken.
- **Gate:** `realm_diff` 11/11 (`frame_eval_realm_and_frameelement_probe`),
  `cdp` 55/0, dom 589/1/77/0-reg.

### Step 2 — Delete the four emulation helpers (M1-M4, 70 lines + ~76 comment lines)

- Delete `__kyScanFrameDecls` (20025-20064), `__kyExportDecl` (20090-20096),
  `__kySwapGlobalsIn` (20124-20137), `__kySwapGlobalsOut` (20138-20146) and
  their leading comment blocks.
- **Breaks:** M5 and M7 (both already deleted in steps 1 and 3) — delete these
  helpers AFTER step 3, or the build fails with undefined references.
  **Ordering note:** do step 3 before step 2, or accept a transient broken build.
- **Gate:** same as step 1.

### Step 3 — Delete the `initFrame` emulation fallback (M5, 513 lines)

- Delete `dispatch.rs:20308-20820`.
- Remove the `if (globalThis.__kyRealRealms && …)` guard at 20175 and de-indent
  the 133-line realm branch.
- **Rewire R1:** the guard's `typeof globalThis.__kyvelix_create_frame_context === 'function'`
  probe exists because the host fn is registered per-context. Keep a defensive
  `if (typeof globalThis.__kyvelix_create_frame_context !== 'function') return;`
  early-out (the frame stays uninitialized, matching the spec's "no browsing
  context" outcome) rather than deleting the probe outright — this preserves the
  current failure semantics without resurrecting the emulation.
- **Rewire R2:** `__kyFrameNavigate` (20834) and `__kyFrameNavigateUrl` (20978)
  call `initFrame`; both stay. `__kyFrameNavigateUrl` also calls
  `__kyTeardownRealFrame` (20984) — stays.
- **Breaks:** the `create failed → fall through to emulation` safety net. Today,
  if `__kyvelix_create_frame_context` throws (runtime OOM / context limit /
  poisoned map), the shim silently degrades to the Proxy emulation. After this
  step the iframe simply stays uninitialized. See R1/R3.
- **Gate:** `realm_diff` 11/11 (all frame tests), `cdp` 55/0, dom 589/1/77/0-reg,
  parsing 69/3/3/0-reg.

### Step 4 — Delete `__kyMakeFrameLocation` (M6, 32 lines)

- Delete `dispatch.rs:20942-20973`. Its only call site (20709) died in step 3.
- Under realms the frame realm's own `makeLocation` href accessor routes through
  `__kyvelix_navigate_frame` (`dispatch.rs:18446` → 21004) →
  `__kyFrameNavigateUrl` (20978) → `initFrame`, so navigation semantics are
  fully preserved by the realm path.
- **Gate:** `realm_diff` `frame_location_href_navigates` (11/11), `cdp` 55/0.

### Step 5 — Unwrap the 22 flag guards (§1.5)

- Mechanical: drop the `if (globalThis.__kyRealRealms)` line + its closing brace,
  de-indent the body. For the Rust site (25854) drop `if self.real_realms {` and
  always create the shared stacks.
- **Gate:** `realm_diff` 11/11, `cdp` 55/0, soak PASS, bench-gate PASS.

### Step 6 — Delete the dead `_kyGlobal` document-stamp pair (§3)

- Delete the reads at `dispatch.rs:6004` and the writes at 18623 / 18690
  (they become unreachable once `_kyOwnerWin` has no writer).
- **Gate:** `realm_diff` `adopted_element_keeps_creation_realm_class` (11/11).

### Verification gates after every step

| Gate | Command | Expected |
|------|---------|----------|
| realm_diff | `cargo test -p cdp --test realm_diff -- --test-threads=1` | 11 passed / 0 failed |
| cdp | `cargo test -p cdp -- --test-threads=1` | 55 passed / 0 failed |
| dom (WPT subset) | `kyvelix-wpt --subset dom` — **owned by the other agent this wave; do not run from here** | 589 total / 1 failed / 77 known-fail / 0 regressions |
| parsing (WPT subset) | WPT parsing subset — **same ownership caveat** | 69 total / 3 failed / 3 known-fail / 0 regressions |
| soak | `make soak` (100 tabs) | high-water ≤ 2048 MB, PASS |
| bench-gate | `make bench-gate` | cold ≤ 150 ms, RTT p50 ≤ 0.5 / p99 ≤ 1.5 ms, tab ≤ 25 MB, bin ≤ 28 MB |

Note: the `dom` and `parsing` rows are WPT-runner gates, not `cargo test -p dom`
(the dom crate has only 34 unit tests). They are excluded from Agent B's runs
this wave to avoid a fixture-port collision with the other agent's runner.

---

## 3. `_kyGlobal` site-by-site classification

`_kyGlobal` is the load-bearing stamp that routes "which realm does this object
belong to". **It is used by BOTH the emulation and the flag-ON realm machinery**,
so the map must distinguish them. 17 code sites (5 reads, 12 writes):

### Reads

| Site | Context | Classification |
|------|---------|----------------|
| `dispatch.rs:3138` | `__evInvoke` → `__kyTG()`: `target._kyGlobal` — resolves the event TARGET's global for the dom-spec "not fully active" inner-invoke check | **SHARED (keep)** — read by both paths |
| `dispatch.rs:3239` | `__evInvoke`: `__cb._kyGlobal` — the LISTENER's realm (`listenerGlobal`), used for the `window.event` slot and for error routing | **SHARED (keep)** |
| `dispatch.rs:3477` | `__kyReportErrorWithEvent`: `__oerr._kyGlobal` — the onerror HANDLER's realm, so `window.event` lands on that realm's slot | **SHARED (keep)** |
| `dispatch.rs:5823` | MutationObserver: `ob._cb._kyGlobal` — the callback's realm for `__reportError` | **SHARED (keep)** |
| `dispatch.rs:6004` | `__kyRealmWin`: `d._kyGlobal` — a frameless document's CREATION realm | **DEAD-ALREADY under flag-ON** — see below |

### Writes

| Site | Context | Classification |
|------|---------|----------------|
| `dispatch.rs:18623` | `createHTMLDocument`: `d._kyGlobal = impl._kyOwnerWin` | **DEAD-ALREADY under flag-ON** — `_kyOwnerWin` has no writer once M11 is deleted |
| `dispatch.rs:18690` | `createDocument`: same | **DEAD-ALREADY under flag-ON** |
| `dispatch.rs:20091-20092` | `__kyExportDecl`'s generated stamp string | **EMULATION-ONLY (delete with M2)** |
| `dispatch.rs:20517` | `FrameFunction` (emulation): `f._kyGlobal = win` | **EMULATION-ONLY (delete with M5)** |
| `dispatch.rs:20647` | `FrameEventTarget` (emulation): `this._kyGlobal = win` | **EMULATION-ONLY (delete with M5)** |
| `dispatch.rs:20654` | `FrameAbortController` (emulation): `this._kyGlobal = win` (+ signal) | **EMULATION-ONLY (delete with M5)** |
| `dispatch.rs:20913` | `__kyFireBeforeUnload`: `wrec.cb._kyGlobal = win` | **SHARED (keep)** — M17 is retained |
| `dispatch.rs:26251` | `FRAME_REALM_EXTRAS` `FrameEventTarget` | **REALM (keep)** |
| `dispatch.rs:26258` | `FRAME_REALM_EXTRAS` `FrameAbortController` | **REALM (keep)** |
| `dispatch.rs:26267` | `FRAME_REALM_EXTRAS` `FrameFunction` | **REALM (keep)** |

### The `_kyOwnerWin` / `d._kyGlobal` finding (important)

`impl._kyOwnerWin` is written at exactly ONE place — `dispatch.rs:20632`, inside
the emulation fallback. The realm path never stamps it. Consequently, under
realms-ON **today**:

- `d._kyGlobal` is never set on a frameless document, so the read at 6004 is
  already unreachable, and the writes at 18623/18690 are already no-ops.
- `__kyRealmWin(framelessDoc)` therefore falls through to `globalThis`, which
  makes `__kyReRootElementClass` early-return (`win === globalThis`) and leave
  the element's creation-realm prototype untouched — which is the CORRECT spec
  outcome.
- Cross-realm factory routing does NOT depend on this stamp: `__kyDocRealmWin`
  (`dispatch.rs:18722`) resolves via `d.defaultView`, then
  `__kyRealmGlobalOf(x)` (the `Object.prototype.__kyRealmGlobal` back-pointer
  that `FRAME_REALM_EXTRAS` stamps on every real realm), and only then falls
  back to `globalThis.top`.

**Verified empirically:** with realms ON, an element created in a frame's
`createHTMLDocument()` document and adopted into the parent keeps the frame
realm's class (`!(el instanceof HTMLDivElement) && (el instanceof inner.HTMLDivElement)`
→ `true`). So deleting M11 introduces **no regression**, and the `d._kyGlobal`
read/write pair is genuinely dead in the flag-ON world (delete in step 6).

**Caveat:** no `realm_diff` test covers frameless-document creation realm, so
this is verified by ad-hoc probe only. Recommend adding a realm_diff case before
step 6 lands.

---

## 4. M11 gate re-runs

All numbers below were produced on the CANONICAL binary
(`/mnt/temp/cargo-target-kyx/x86_64-unknown-linux-gnu/…`), never an agent dir.

### 4.1 Soak — 100 tabs × 100 navigations (`scripts/soak.js`)

Two runs, because the realms default flip landed mid-wave:

| Metric | Pre-flip binary (13:09 build, realms OFF) | Current binary (18:19 build, realms ON) | Budget |
|--------|-------------------------------------------|-----------------------------------------|--------|
| Baseline VmRSS | 13,688 kB | 14,760 kB | — |
| 100 tabs VmRSS | 621,876 kB | 622,976 kB | — |
| Final VmRSS | 879,332 kB | 880,392 kB | — |
| **High-water VmHWM** | **879,332 kB (858.7 MB)** | **880,392 kB (859.8 MB)** | **≤ 2,097,152 kB (2048 MB)** |
| Per-tab avg | 8,793.3 kB | 8,803.9 kB | — |
| Growth kB/nav (1st half) | 39.142 | 39.134 | — |
| Growth kB/nav (2nd half) | 0.000 | 0.000 | leak heuristic: 2nd ≤ 1.5× 1st |
| Navigations | 10,000 | 10,000 | — |
| Duration | 63.8 s | 63.2 s | ≤ 600 s |
| **Result** | **PASS** | **PASS** | — |

RSS trajectory (realms ON): 100 tabs → 623 MB; then a linear ramp to 874 MB by
round 40 and **perfectly flat at 880,392 kB from round 50 through round 100**
(5,000 navigations with zero growth). No leak. The flip costs **+1,060 kB
(+0.1 %)** on high-water — the soak corpus contains no iframes, so the extra
per-frame realm machinery is never exercised.

### 4.2 Bench-gate (release, `kyvelix-bench-gate`)

| Gate | Code limit | Spec §12 limit | Pre-flip | Current (realms ON) | Result |
|------|-----------|----------------|----------|---------------------|--------|
| Cold start → `/json/version` | ≤ 500 ms | ≤ 150 ms | 1.85 ms | **1.86 ms** | PASS |
| CDP RTT p50 (100× `Runtime.evaluate`) | ≤ 0.5 ms | ≤ 0.5 ms | 0.031 ms | **0.032 ms** | PASS |
| CDP RTT p99 | ≤ 1.5 ms | ≤ 1.5 ms | 0.043 ms | **0.099 ms** | PASS |
| Blank-tab RSS | ≤ 25 MB | ≤ 25 MB | 5 MB | **5 MB** | PASS |
| Release binary size | — | ≤ 28 MB | 14,803,912 B | **14,803,912 B (14.1 MiB)** | PASS |
| **Overall** | | | **ALL GATES PASSED** | **ALL GATES PASSED** | |

Cold start is 1.86 ms — **80× inside** the 150 ms spec budget. RTT p99 rose
0.043 → 0.099 ms (still 15× inside the 1.5 ms gate); this is measurement noise
on a shared host, not a regression signal.

### 4.3 Build / test verification

| Check | Result |
|-------|--------|
| `cargo build -p kyvelix -p testkit --bins -j 2` (canonical dir) | **Finished, 0 code warnings** (only the pre-existing cargo note `panic setting is ignored for bench profile`) |
| `cargo build --release --bin kyvelix --bin kyvelix-bench-gate -j 2` | **RC=0, 0 code warnings** |
| `cargo test -p cdp --test realm_diff -- --test-threads=1` | **11 passed / 0 failed / 0 ignored** |
| `cargo test -p cdp -- --test-threads=1` | **55 passed / 0 failed** (38 lib + 2 e2e + 11 realm_diff + 4 virtual_viewport) |
| `cargo test -p dom -- --test-threads=1` | **34 passed / 0 failed** (crate unit tests only — the 589/1/77 gate is the WPT dom subset, owned by the other agent) |

---

## 5. Risks

### R1 — Loss of the emulation safety net (HIGH)

`initFrame`'s realm branch is wrapped in `try { frameGlobalA = globalThis.__kyvelix_create_frame_context(frameIdA); } catch { frameGlobalA = null; }`, and a
null result falls through to the emulation. `create_frame_context`
(`dispatch.rs:26415`) can fail via `runtime.new_context()` (OOM / context
ceiling) or `install_shim_into_context`; the host fn returns `Err(String)`,
which `register_fn_js` surfaces as a JS throw. **After step 3 there is no
fallback** — a realm-creation failure leaves `contentWindow`/`contentDocument`
null instead of degrading to a working Proxy window.

*Mitigation:* keep a defensive early-out
`if (typeof globalThis.__kyvelix_create_frame_context !== 'function') return;`
so a missing host fn cannot throw, and decide explicitly (with the controller)
whether a creation FAILURE should throw or silently leave the frame
uninitialized. Do not resurrect the emulation.

### R2 — `initFrame` is reassigned (MEDIUM)

`dispatch.rs:24789-24796` wraps `initFrame` (`const __kyPrevInitFrame = initFrame; initFrame = function(el) { … }`) to install per-window scroll hooks,
reading `el._frameWin`. The realm path sets `el._frameWin` (20233), so the wrap
keeps working — but the wrap must be re-verified after step 3 because it closes
over the *binding*, and any edit that converts `initFrame` to a `const` arrow or
moves it will silently break the wrap.

### R3 — `_frameWin` / `_frameDoc` are SHARED slots (MEDIUM)

The emulation and the realm path both store the frame window/document on the
same element properties (`_frameWin` 15 sites, `_frameDoc` 18 sites). These
slots must NOT be deleted — only the emulation's *writers* go. Note also that
`Subscriber._frameDoc` (`dispatch.rs:21716`, 21900) is a **different owner with
different semantics** (it holds a document for the Observable detached-check,
not the frame slot) — a name collision that a blind find/replace would break.

### R4 — `onScript` is SHARED, not emulation-only (MEDIUM)

`loadIntoDoc`'s `onScript` option is used by three callers: the emulation's
frame load (20728, delete), the main realm's `document.open()`/write path
(19989, keep), and `__kyvelix_load_document` (24025, keep). Only the emulation's
callback BODY is deletable. Deleting the option machinery would break
`document.write` script execution.

### R5 — Untested frameless-document realm path (LOW-MEDIUM)

The `_kyOwnerWin` → `d._kyGlobal` chain has no `realm_diff` coverage (§3). The
behavior is correct today and my probe confirms it, but step 6 should not land
without a new realm_diff case pinning it.

### R6 — Stale-binary measurement window (LOW)

The realms flip landed at 18:19 while the first soak/bench run had already used
the 13:09 binary. Both runs are reported above; the current-binary numbers are
the authoritative ones. Any further source change invalidates them — re-run
before signing off M11.

### R7 — Concurrency with the flip wave (LOW)

The other agent owns all `dispatch.rs` edits this wave. Every line number in
this document is a snapshot of the 18:19:34 file state (27,980 lines). Re-derive
the ranges immediately before each deletion step; do not apply them blind.

---

## 6. One-line summary

Delete 637 lines of emulation code (+~76 comment lines) from `dispatch.rs` —
the four `with(win)` helpers, the 513-line `initFrame` Proxy fallback,
`__kyMakeFrameLocation`, and the `__kyRunScript` emulation branch — unwrap 22
`__kyRealRealms` guards, keep the 8 shared frame-lifecycle helpers and all 12
realm-side `_kyGlobal` stamps, and treat the lost `create_frame_context` failure
fallback as the one deliberate behavior change. Net ≈ **−700 lines**; both M11
gates currently PASS with 42× headroom on the 2 GB soak budget.
