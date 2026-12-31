# Kyvelix — the text scraper

*Last updated 2026-12-27 (WKA165). **Corrected by WKA158/WKA160/WKA161/WKA162/WKA164**:
the `0.19×`/`0.29×`/`13-of-13-faster` speed headline, the "median Jaccard 0.848 /
vercel 3.24× / 6-of-13 equivalent" text-parity reading, and the
`KYVELIX_VIS_FETCH_CSS` "+335 ms / 0.68→0.97 / tier-0-reply-only" claim are all
**withdrawn** — see §3.1, §3.2 and the env table. Earlier: WKA45; WKA61
corrections for `KYVELIX_VIS_FETCH_CSS`, WAF classification and the
site-policy/compat/repro pointers; **WKA70 claims-audit corrections
M1/M6–M9/M11/M13**; **WKA72: the WKA53 CLI-path win is verified, not
UNVERIFIED** — `wka53-report.md` — see `wka69-claims-audit.md` §3. This document
defines what the product is, how the pipeline works, what it measures, and what
it does not do. Every number carries the wave report it came from; nothing here
is inferred.*

## 1. What the product is

**Kyvelix returns the text behind the JavaScript of a web page.**

Given a URL it produces, in reading order, the page's text — plus the page's
embedded structured payload when the text lives in JSON rather than markup. It
does this without rendering:

* **no paint, no rasterisation, no screenshots**
* **no CSS layout, no computed geometry as a product** (a deterministic Rust
  stub geometry exists for visibility questions only)
* **no font loading / shaping, no canvas, no WebGL, no media decoding**
* **no page-JS execution at all** for the majority of real pages (§3, §5)

The engine still contains the full browser (dom/css/layout/jsrt/net/stor/fp/cdp)
because that is where the parser, the network identity and the CDP surface come
from — but the *product path* is `extraction mode`
(`KYVELIX_EXTRACTION_MODE=1`) and the *product verb* is
`Kyvelix.extract` / `kyvelix scrape`.

The one thing that is **not** de-scoped is identity: the request must be
indistinguishable from Chrome 131 on the wire and in the JS surface a WAF can
probe (§6). Being faster is worthless if the answer is a bot interstitial.

### 1.1 De-scoped in the 2026-12-25 pivot (deliberately, not "unfinished")

| area | status |
|---|---|
| Rendering, paint, screenshots, visual diffing | **out of scope** — the engine has no product path that paints |
| CSS layout fidelity (flex/grid/float goldens) | **out of scope for the product**; kept compiling for the browser/WPT path |
| Fonts (loading, shaping metrics, `document.fonts` as a product) | **out of scope** |
| Canvas / WebGL / AudioContext *rendering* | **out of scope**; a fingerprinted stub surface remains for anti-detection (§6) |
| JS-execution *precision* as a goal in itself (Test262/WPT conformance for its own sake) | **maintenance only** — it matters only where a page's own bundle must run to produce text |
| Being a drop-in *browser* (Playwright/Puppeteer visual flows) | **not the product**; CDP compatibility is kept because operators use it to drive extraction |

Rationale, measured: the cost of a page is its **first-party JS + hydration**,
not our CSS (WKA21 §3 tallied 150 external scripts across 11 sites and found
**3** genuine ad/analytics tags; aliexpress ships **zero** cross-domain scripts
and still costs 18.6 s). Chasing CSS/font/canvas parity therefore buys nothing
for time-to-text, while tier-0 (§3) removes the JS cost outright.

## 2. The pipeline (tier-0 first, JS last)

```
URL
 │  net (Chrome-131 identity: TLS/H2/H1/QUIC, §6)
 ▼
Rust HTML parse ──► DOM arena (NodeId = u32, SoA)
 │
 ├─(1) TIER-0 EXTRACT        runners on the arena at commit time, zero JS.
 │        t_first_text_ms = nav start → tier-0 text complete.
 │        no JS world, no page script, no subresource fetch.
 │
 ├─(2) IFRAME MERGE          same-origin <iframe src> fetched once, parsed,
 │        extracted, merged; srcdoc/data: decoded inline (no network);
 │        cross-origin frames are NEVER fetched.
 │
 ├─(3) PAYLOAD TEXT          SSR/hydration payload read from the arena
 │        (__NEXT_DATA__, self.__next_f RSC stream, __NUXT__,
 │         __INITIAL_STATE__/__PRELOADED_STATE__/__APOLLO_STATE__,
 │         ytInitialData, JSON-LD). Served as `json`, never mixed into `text`.
 │
 ├─(4) SUFFICIENCY GATE      decide from signals that already exist:
 │        text chars, text/HTML ratio, node count, <script count,
 │        payload presence, block shape.
 │        `Sufficient` / `SufficientPayload` ⇒ SKIP the whole page-JS path.
 │        `Empty` / `ThinChars` / `ThinRatio` / `PayloadShell` / `BlockShape`
 │        ⇒ escalate.
 │
 └─(5) ESCALATION           first-party script policy (opt-in) + PLATEAU STOP:
          sample live visible text ≤1 probe/100 ms; abandon the remaining
          scripts after 300 ms with no growth, gated by a 1000-char floor.
          DCL/load still fire from Rust; no waiting for load/hydration quiescence.
 │
 ▼
(6) EXTRACT FROM THE ARENA   `Kyvelix.extract` → `text` (+ `json`), text freeze:
                             a tier-0-skipped target serves max(live, frozen
                             tier-0), so page JS can add text but never delete it.
```

**Optional, off by default — (7) CLICK REVEAL.** Text behind "show more" /
accordions does not exist until the page's own handler runs, so nothing above
reaches it. `KYVELIX_REVEAL_CLICKS=1` adds a bounded pass on the first
`Kyvelix.extract`: materialise the deferred shim, click the first
not-yet-clicked expander in document order, pump the timer queue, re-walk the
arena, repeat (≤5 clicks, hard cap 12, 3000 ms budget). The reply is
`max(revealed, best intermediate, frozen tier-0)`, so it can add text but never
shrink the default answer. Measured: gov.uk **+10,249 chars** in 2 clicks
(+1,484 ms), storefront pages yes, docs/wiki/gov-article/QA **0** — full table
in `docs/scrape-cli.md` §"Reveal clicks" (WKA77).

Why tier-0 exists, measured (WKA27 §1): aliexpress' text arrives only when
hydration finishes — 18.6 s — while tier-0 needs milliseconds; bbc's tier-0
text is **byte-identical** to its post-JS text (14,360 chars) and arrived in
99 ms instead of a 19.7 s timeout. (WKA27's 14,360-ch bbc and WKA38's 12,804-ch
/ 0.635 wiki are the commit-time-arena campaign at load 15; WKA52/59's
14,502-ch / 0.6785 wiki is the later one-run campaign at load 22–61 — different
campaigns, do not subtract across them. The same applies to bbc's 7,665 ch in
§2 below and 7,060 ch in `docs/site-policy.md`.)

Why the text freeze exists (WKA34): react.dev and bbc.com are Pages-Router
documents whose *own hydration wipes the SSR tree*. A client that touches the
JS DOM (Playwright/Puppeteer/Selenium all poll `readyState`) saw **0 text** and
61/95 live DOM nodes. The canonical extract now serves `max(live, frozen
tier-0)` ⇒ react.dev **7,911 chars**, bbc **7,665 chars**, byte-identical
across runs (WKA38 §3).

### 2.1 Environment knobs and defaults (authoritative: `crates/cdp/src/native_fastpath.rs`)

| knob | default | meaning |
|---|---|---|
| `KYVELIX_EXTRACTION_MODE` | off (set by `kyvelix scrape`) | the product mode: no paint, no stylesheet fetch, DOM-only selectors, tier-0 active |
| `KYVELIX_TEXTFIRST` | **on** | master switch for tier-0 (walk + gate + skip + plateau); `0` restores pre-WKA27 behaviour exactly |
| `KYVELIX_TIER0_MIN_CHARS` | `200` | minimum tier-0 visible chars to stand alone |
| `KYVELIX_TIER0_MIN_RATIO` | `0.015` | minimum visible-text/HTML-bytes ratio (evidence-chosen: every page whose JS adds text measured below it, every complete-SSR page above) |
| `KYVELIX_TIER0_PAYLOAD_TEXT` | **on** | count a recognised framework hydration payload toward sufficiency (only consulted on a thin-visible document) |
| `KYVELIX_TIER0_PAYLOAD_MIN_CHARS` | `300` | payload content floor for that upgrade |
| `KYVELIX_TEXT_PLATEAU_MS` | `300` | escalation plateau window; `0` disables the stop |
| `KYVELIX_TEXT_PLATEAU_MIN_CHARS` | `1000` | plateau floor — the stop never fires before this much visible text (without it aliexpress returned 0 chars) |
| `KYVELIX_IFRAMES` | **on** | same-origin iframe text merge |
| `KYVELIX_IFRAME_MAX` / `_MAX_BYTES` / `_BUDGET_MS` | `8` / `512 KiB` / `1200` | hard frame budgets (one level, not nested) |
| `KYVELIX_1P_SCRIPTS_ONLY` | **off** | block external scripts whose registrable domain ≠ the document's |
| `KYVELIX_ALLOW_3P_SCRIPTS` | — | suffix allow-list; **mandatory** before enabling 1p-only (`github.githubassets.com`, `bbci.co.uk`) or you strip a site's own CDN |
| `KYVELIX_VIS_CSS` | **on** | free inline-`<style>` visibility plan (`display:none` / `visibility:hidden` / `content-visibility:hidden`) |
| `KYVELIX_VIS_FETCH_CSS` | **off** — by decision (WKA162) | fetch same-origin stylesheets to learn hidden text. **Cost/precision figure corrected (WKA162):** the old "wiki 14,502→9,931 ch, precision 0.68→0.97 at +335 ms" **does not reproduce on candidate `80322eba…`** — today wiki `0.85→0.88` for **+235 ms**, and default-ON would cost **+387 ms summed / +29.8 ms per affected page** for a **4.1 %** payoff ceiling (HN pays **+152 ms for 0 characters**; only **4/13** sites fetch a sheet, **2/13** change text). Two traps: an **EMPTY `KYVELIX_VIS_FETCH_CSS=` reads as ON** (only `0/false/no/off` disable — use `env -u`), and the WKA163 gate (rev 2, landed; **rev 3 adds `unresolved:marker`** — `crates/cdp/src/dispatch.rs`, `test wka163_fetch_gate_reasons`) refuses the fetch when hiding cannot repair the verdict (`empty-text`, `text-thin:*`, `payload-dominant`, `unresolved:selector`) and still fetches for `block-shape` / `unresolved:placeholder` / `unresolved:marker` — the pre-gate measurement on `tools/vis-fixtures/escalating-shell.html` was **22 chars in both arms** and **+200.8 ms** — while a **tier-0-skipped** page is where it earns its keep (`tier0-hides.html`: 16,942 → **16,820** chars); gating the fetch on the verdict is **WKA163, landed** — the 13-site corpus has **not** been re-run against it. Inert on a post-ready extract (see §3.2) |
| `KYVELIX_VIS_CSS_MAX` / `_BYTES` / `_TIMEOUT_MS` | `2` / `512 KiB` / `1500` | sheet budgets; complete-set-or-nothing by default |
| `KYVELIX_LAZY_REVEAL` (+`_STEPS` `_MAX_MS` `_STEP_WAIT_MS`) | **off** / `6` `2500` `250` | bounded scroll-and-re-extract pass; measured to buy **nothing** on 18/18 real pages (WKA32 §3) |
| `KYVELIX_REVEAL_CLICKS` (+`_MAX` `_BUDGET_MS` `_WAIT_MS` `_DEBUG`) | **off** / `5` `3000` `600` | bounded **click**-reveal pass on the first extract: ≤5 clicks (hard cap **12**), 3000 ms budget, 600 ms settle, never-loses-text `max()`. Costs the page-JS path; the one knob that reaches "show more" text (WKA77 — see below) |
| `KYVELIX_NATIVE_DOM` | on in extraction | native DOM IDL path (arena-backed DOM for page JS) |
| `KYVELIX_NATIVE_DOM_PREDICT` | `pages` | restrict the native model to `__NEXT_DATA__` Pages-Router docs (they wipe) |
| `KYVELIX_NAV_DEADLINE_MS` | `20000` | per-navigation page-JS deadline (0 in WPT so the conformance suite is untouched) |
| `KYVELIX_HEAVY_JS` / `KYVELIX_JS_MEMORY_LIMIT_MB` / `KYVELIX_MAX_RSS_MB` | engine defaults | heavy-page JSC auto-selection, per-context memory cap, process RSS guard |
| `KYVELIX_TEXTFIRST_DEBUG=1`, `KYVELIX_NATIVE_DOM_DEBUG=1` | off | decision traces (`[WKA27] gate …`, `[WKA21] 1p-only: blocked_scripts=N`) |

`Kyvelix.textFirstStats` returns `{t_first_text_ms, tier0_chars, ratio, nodes,
scripts, payload_hint, reason, sufficient, skipped, plateau_*}` — the gate's
whole decision is observable, never guessed.

## 3. What it measures (all vs Chrome for Testing 131.0.6778.204, headless)

> **WITHDRAWN (WKA160, on WKA158's measurement): the `0.19×` Chrome geo-mean is
> wrong and must not be quoted.** It came from **`dfe04d82`** — a **pre-pin**
> artifact — measured with `innerText` polled every 25 ms and a 600 ms stability
> rule. Against the pin build with a Chrome readiness definition that is *not*
> flattering to us, **it does not reproduce**. Along with it, **`0.29×`,
> "13 of 13 sites faster", the per-group `0.18×`/`0.29×` rows and HN's `0.80×`
> (all WKA98 §2) are withdrawn** — same artifact, same definition problem.

**Current speed claim — candidate build `80322ebabbd2f0cb649dd69a0e740971165d8407`**
(engine `203114ef…`, 27,760,776 B, 7 bins, `SHA256SUMS` 8/8 + `kyvelix.sha256`
7/7, `REPRO OK` 7/7). WKA158/WKA162 call this arm "the pin build"; **no new pin
is declared here — PIN 5 `fdf46541…` remains the release pin and `80322eba…`
remains the candidate**. Measured **vs real Google Chrome for Testing
131.0.6778.204** (`--headless=new`, fresh profile per run). 13 sites × 10 runs ×
2 arms, **interleaved**, two blocks of 5 as independent replicates. Source:
**`wka158-report.md`** / `wka158-vs-chrome.md` → corrected by **`wka160-report.md`**.

| figure | value (geo-mean E/C) | 95 % CI across sites |
|---|---|---|
| **time-to-text** | **`0.364×`** | `0.254 – 0.529` |
| **elapsed** | **`0.589×`** | `0.375 – 0.907` |
| end-to-end (boot + page) | `0.469×` | `0.336 – 0.623` |
| peak tree RSS | **44.2 MB** med (68.8 max) | Chrome **897 MB** med (1456 p95, 1702 max) |

**Load-robust, not quiet-window.** No quiet window opened, so **two complete
campaigns** were run and both are labelled: A *loaded* (load1 med **8.48**) =
`0.592`; B *clean* (med **5.99**) = `0.587` — **they agree to 1 %**, because the
paired interleaving alternates arms per rep. **No run in the wave happened below
load1 4.0**, so this is a *load-robust* statement about a ratio, not a
quiet-window statement about absolute latency.

**Chrome's readiness definition was deliberately unflattering to us** and
identical on every run: `document.readyState === 'complete'` ∧
`body.textContent.length >= 200` ∧ textContent unchanged across two consecutive
50 ms polls (100 ms). Polling uses **`textContent`** (a DOM walk), not
layout-forcing `innerText`, so the probe adds no layout cost to Chrome's critical
path, and `textContent` counts hidden DOM text ⇒ Chrome's `t_first_text` fires at
or before its visible text, i.e. it is a **lower bound favourable to Chrome**.
`innerText` is read once *after* ready and never folded into timing.

**The honest shape is not a win column.** Elapsed: **9 faster / 2 unchanged /
2 CI-proven SLOWER**; time-to-text: **11 faster / 1 unchanged / 1 slower**.

* **`example` `1.853×` [1.755, 1.957] and `lite.cnn` `1.772×` [1.637, 1.940]**
  are **real losses, not noise** — the two smallest, most static pages in the
  set, where Chrome ≈151 ms beats our ≈250–280 ms floor.
* `wiki` is the one TTE regression (**`1.469×`**): Chrome has 322 ms of text
  where we take 489 ms. "Faster on elapsed, slower on TTE" is not a
  contradiction — we get *all* our text later but finish the page sooner.
* The advantage **scales with page weight** (bbc `0.089`, go.dev `0.247`,
  usa.gov `0.314`) and **inverts on trivial pages**.
* **The static-page TTE floor is now the biggest remaining product gap** — see
  §7.1.

**vs PIN 5 `fdf46541…` (engine `89fe1fc3…`), quiet-window interleaved** (load1
2.94–4.92, med 4.24; 13 sites × 10 runs × 2 arms, order alternated): elapsed
geo-mean **`0.695` [0.676, 0.720]**, **7/13 CI-proven wins, 6/13 washes,
0/13 regressions**; **TTE parity `1.029` [0.937, 1.094]** (this pin delivers
text no sooner — it *finishes* sooner); text **byte-identical on 11/13** sites
(`github`, `bbc` have no fixed point in either arm — a flag, not a regression).
`≤0.70` is **not** reproducible (P(geo ≥ 0.70) = 0.383) ⇒ **publish the range
`≈0.69–0.79` (21–31 %) with the window named every time**, never a single bare
number: 0.686 / 0.709 (WKA156(2)) · 0.733 (WKA127) · 0.773 / 0.793 (WKA148).
Source: `wka156-report.md` (block 2).

**Retained campaign — artifact `2a7f19be8eeeb0ec9b18f6580fa8e5b430aa0f15`**
(engine 25,851,112 B, sha256 `8b8eba08…b0be355a`, full-test-green 21/21),
extraction mode, QuickJS. Source: `wka38-report.md` →
`RELEASE-TEXT-2a7f19be-v2.md`. Kept because most per-site prose below is written
against it; **do not mix the two campaigns' absolute numbers.**

### 3.1 Time to text

> **WITHDRAWN rows (WKA160).** Every **ratio** in the `dfe04d82` column below —
> the geo-mean `0.19×`/`0.29×`, the `0.18×`/`0.29×` per-group values and HN's
> `0.80×` — is **withdrawn** and must not be cited. They were measured on a
> **pre-pin** artifact with `innerText`/600 ms Chrome readiness and do not
> reproduce on the pin (§3 headline: `0.364×` TTE, `0.589×` elapsed). The
> non-ratio facts in the same rows (how many sites skip page JS, engine-side
> `t_first_text`, the payload mechanism) are unaffected and are kept.

| figure | value | source |
|---|---|---|
| geo-mean TTE vs Chrome | **`0.364×` [0.254, 0.529]** on the candidate build `80322eba…` — ~~`0.19×` on `dfe04d82`~~ **WITHDRAWN** | WKA158 §0; corrected WKA160 |
| elapsed vs Chrome | **`0.589×` [0.375, 0.907]**, 9 faster / 2 unchanged / 2 slower | WKA158 §0/§3 |
| tier-0-skipped group ratio | ~~`0.18×` (`dfe04d82`)~~ **WITHDRAWN** — no honest per-group ratio is published; the pin's aggregate TTE is `0.364×` | WKA160 |
| escalated group (example, github) | ~~`0.29×` (`dfe04d82`), 0.35× (`2a7f19be`)~~ **WITHDRAWN**; on the pin the non-equivalent sites are named individually (`example` elapsed `1.853×` **SLOWER**, github elapsed `0.590×`) | WKA160; WKA158 §3 |
| sites that skip page JS entirely | **11 of 13** — 9 tier-0 + **2 payload** (vercel, nextjs); 9 of 13 on the older `b60c390d` tree (WKA31 §2 — the 9–10/13 range quoted elsewhere is the pre-WKA35 tree, where vercel/nextjs still escalated) | WKA38 §2, WKA31 §2 |
| `t_first_text` (engine-side) | **21–614 ms** across the 13 sites on `dfe04d82` (fastest example 21, slowest wiki 614); 60–1,307 ms on `2a7f19be`. Engine-internal, so independent of the Chrome readiness definition. On escalated sites the tier-0 text is already in memory before nav-idle (example 59 ms, github 90 ms on the older tree). The extract call answers after nav-idle. | WKA98 §2, WKA38 §2, WKA31 §4 |
| weakest sites on the pin | **`mdn` elapsed unchanged `0.984` [0.752, 1.305]**, `kernel` unchanged `1.221` [0.977, 1.530] — honest washes, not wins. ~~HN `0.80×` (`dfe04d82`)~~ **WITHDRAWN**; HN is currently an elapsed wash (`0.883` faster, TTE `1.013` unchanged) | WKA158 §3; WKA160 |
| what moved vercel/nextjs | payload sufficiency (WKA35): vercel 4,744 → **734 ms**, nextjs 2,538 → **329 ms**, both now `skipped:sufficient:payload`; on `dfe04d82` they are 244 / 228 ms | WKA35 §3, WKA38 §2, WKA98 §2 |

Absolute milliseconds are inflated by host contention (`dfe04d82`: load
6.7–13.9 median 9.4; `2a7f19be`: load 11.6–16.9 median ≈15). **Ratios are only
as good as the Chrome readiness definition that produced them** — the earlier
"the ratio moved `0.29×` → `0.19×` with the tree, not with the load" reading is
therefore **withdrawn**: it was the *definition* and the *artifact*, not a
tree improvement. The current claim is the pin table in §3, and it is
**load-robust** (two campaigns 1 % apart, no run below load1 4.0), not
quiet-window.

### 3.2 Text fidelity (WKA30 protocol: multiset word-bigram vs Chrome's `getComputedStyle`-visible walk)

| figure | value | source |
|---|---|---|
| **precisions on `dfe04d82`** | **wiki 0.927** (was **0.635**), **github 0.608** (was **0.475**), **usa.gov 0.917** (was 0.805), **bbc 0.998**; recalls wiki 0.981 / github 0.786 / usa.gov 0.997 / bbc 0.998 — **the published over-inclusion defect is largely repaired** (wiki text 12,804 → 10,514 ch) | WKA98 §3 |
| recall ≥ 0.92 | **11 of 13** sites (exceptions: github 0.785 = live feed, nextjs 0.816) | WKA38 §3 |
| zero missed Chrome leaf blocks | **11 of 13** (mdn misses 1, github 11) ⇒ **under-extraction is effectively gone** | WKA38 §3 |
| byte-identical sites | example, news.ycombinator, lite.cnn.com (recall 1.000 / precision 1.000) | WKA38 §3 |
| **the residual defect** | **over-inclusion** — but **not "CSS-hidden text only"** (corrected by WKA161/WKA162). On `dfe04d82` WKA98 attributed ~10 % of our wiki text to CSS-hidden leakage (4,645 ch Chrome dropped) and 4,126 ch on github, down from 36 % on WKA38's 12,804-ch baseline. **WKA162 later showed the largest single case is not CSS at all**: vercel's excess does **not** move even with all 3 same-origin sheets fetched and applied (1.18 MiB, 16 nodes pruned) ⇒ that over-inclusion is **SSR/JS nav-boilerplate**, not hidden CSS. *The 14,502-ch / 0.6785 figures below are WKA52/59's one-run campaign at load 22–61 — a different campaign, do not subtract across them.* | WKA98 §3, WKA38 §3; corrected WKA162 |
| **ratio vs the *specified* reference (input-identical)** | **vercel `0.84×` · github `1.32×` · mdn `0.90×` · react `0.98×` · usa.gov `1.08×` · example/HN `1.00×`** — see the reference-artefact correction below | WKA161 §1; WKA164 |
| noise floor | Chrome-vs-Chrome control 1.000 on 10/13, 0.960–0.997 on the 3 live pages (WKA38); 1.000/1.000, 0.998/0.990, 1.000/1.000, 1.000/1.000 on the four WKA98 sites ⇒ the gaps are real, not measurement noise | WKA38 §3, WKA98 §3 |

Cause, named: extraction mode fetches no stylesheets, so a subtree hidden by an
external class rule stays in our text. The char budget matches the precision
deficit exactly (wiki 4,588 of 12,804 ≈ 1−0.635; that arithmetic only closes on
the 12,804-ch baseline — see the campaign note in the table above). On
`dfe04d82` the same cause remains but now accounts for only ~10 % of our wiki
text (4,645 of 10,514 ch) — **WKA98 §3**.

**Reference-artefact correction (WKA161 → WKA164).** A *later* campaign (WKA158
§4) reported "over-inclusion" as **vercel `3.24×`, median Jaccard `0.848`,
content-equivalent on 6/13 sites**. **That reading is withdrawn: it was an
artefact of the reference method, not a defect of that size.** WKA158's Chrome
reference walked `body.innerText`, and `content-visibility:auto` blocks **report
`el.innerText === ''` while Chrome paints them** (3 blocks measured) ⇒ Chrome
was **under-counted** and our ratio inflated. The old `rI = 3.236` reproduces
exactly, which is the proof it is a definition artefact. Against the *specified*
`getComputedStyle` walk (input-identical replay), the ratios are **vercel
`0.84×` (not 3.24×) · github `1.32×` · mdn `0.90×` · react `0.98×` · usa.gov
`1.08×` · example/HN `1.00×`**. No new 13-site equivalence count exists ⇒
**quote only these 7-site ratios**, never a 13-site "N-of-13 equivalent" number.

**Duplication is not the mechanism, and no dedupe shipped.** Repeats total
**29 words over 7 sites, 0 on vercel** (0.3 % of our words), and **every one is
text Chrome also shows** (github "Read customer story" ×3 ours = ×3 Chrome;
usa.gov nav ×3 = ×3). A `NodeId`/content-hash subtree dedupe would therefore
**delete legitimate content — a recall regression** — to remove 29 words, so it
was **deliberately not shipped**; the adjacent-identical-block variant was
prototyped against the data and rejected for the same reason. There is no
"same subtree reachable twice" source (`dom::extract` never walks shadow roots).

**Residuals, named (neither is fixed).** **github 219 words** are **not in the
document at all**: the repo listing ships a placeholder in each commit cell
(`<td class="react-directory-row-commit-cell"><div class="Skeleton …">`) and the
commit subjects are filled by a deferred client-side request *after* load, so no
stylesheet plan can create them (measurement below). The
`github.githubassets.com` cascade is a separate cost, **not this residual's
cause**: it is a **same-org CDN**, admitted since **WKA163**
(`SAME_ORG_CDN_SUFFIXES` classifies it), but it has more sheets than the 2-sheet
cap ⇒ **not fetched by default: do not state it as fixed**. The shape is pinned
offline, not just asserted here: `test wka163_fetch_gate_reasons` cases 6/7
serve a page with three same-org sheets and no script, and measure
`skip=same-org-over-cap` with **zero** CSS requests at the default cap, then
`skip=null` with all three sheets fetched and the sheet-hidden token gone at
`KYVELIX_VIS_CSS_MAX=3`. **A github run at a raised cap is measured, and it
recovers nothing** (2026-12-31, artifact `52112732422` = commit `8010379`, live
network, 2 runs per arm, `tools/measure/vis-fetch-report.sh`): at the 2-sheet
default the pages skip `same-org-over-cap` with **0** sheets fetched; at
`KYVELIX_VIS_CSS_MAX=24` + `KYVELIX_VIS_CSS_BYTES=8388608` +
`KYVELIX_VIS_CSS_TIMEOUT_MS=6000` the **whole** same-org cascade is fetched and
the plan applies — `github.com/features/actions` 20 sheets / 2,664,851 B /
292–300 ms / 12 nodes pruned, `github.com/torvalds/linux` 21 / 2,619,831 B /
312–358 ms / 28 pruned, `github.com/` 21 / 2,705,941 B / 320–340 ms / 13 pruned,
every arm with `foreign=0`, `fetched == external` (cascade complete),
`vis_hidden=0` — and yet the extract reply is **byte-identical** to the off arm
on both stable pages (`/features/actions` 3,971 chars / 608 words, sha256 prefix
`e9ce249a…`; `/torvalds/linux` 8,269 chars / 760 words, `f9b5be5c…`), with
`tier0_chars` unmoved. So the residual is **not a cap consequence and not a
"sheet-content" one either**: the fetched `githubassets.com` cascade removes **0**
of the 219 words because the words are **not in the fetched HTML yet**. The
mechanism is a deferred render, measured 2026-12-31 on `/torvalds/linux` with
artifact `52112732422`: the served HTML carries **42**
`react-directory-row-commit-cell` cells and **85** `Skeleton` placeholders and
**0** occurrences of `Merge tag`, while headless Chrome's
`document.body.innerText` on the same page contains **26** of them. Word totals
for that page: ours (`stop_reason=tier0`) **8,269 chars / 760 words**, Chrome
**10,118 chars / 943 words** (whitespace tokens) — the ~200-word gap is the
post-load cells. The control page in the same session, `/features/actions`,
shows the reverse (`tier0` **610** words vs Chrome **604**), so the gap is the
deferred markup, not github in general. Operator consequence: the reply already
carries the signal (`has_scripts:true`, `deferred_js_dom:true`); the tier-0
answer is served **without** waiting for the fragment, and only a live-DOM lane
sees those words, so 219 stays the honest number. **"The cap is the lever" is
withdrawn.** The same session's positive
control keeps the null honest: the identical harness does move text on
`tools/vis-fixtures/` (`same-origin.html` 16,946 → **16,815**,
`tier0-hides.html` 16,942 → **16,820**, 2 runs each). **usa.gov 34 words** sit
behind a **JS-set `hidden`** attribute (the HTML carries none) ⇒ **unreachable at
tier-0 by definition: a limitation, not a bug**. vercel's excess is SSR/JS
nav-boilerplate and does not move even with all 3 same-origin sheets applied —
same-org CSS cannot reach it either.

**`KYVELIX_VIS_FETCH_CSS` — the cost figure is corrected.** The long-standing
"wiki `0.68 → 0.97` for **+335 ms**" claim **does not reproduce on candidate
`80322eba…`**:
today it is wiki **`0.85 → 0.88`** (Jaccard 0.81 → 0.83) for **`+235 ms`**
(WKA162, source-pinned correction). The knob **stays opt-in by decision**: a
default-ON pays **+387 ms summed / +29.8 ms per affected page** for a **4.1 %**
payoff ceiling (6.9 % at 4× the bound), **HN pays +152 ms for 0 characters**,
only **4/13** sites fetch any sheet and **2/13** change text. Two operator traps:
(a) **an EMPTY `KYVELIX_VIS_FETCH_CSS=` reads as ON** — only `0/false/no/off`
disable it, so use `env -u KYVELIX_VIS_FETCH_CSS`; (b) sheets are currently read
**before** the tier-0 verdict, so **tier-0-skipped pages pay too** (13/13 sites
answer `stop_reason=tier0`, `text_source=frozen`, `live_chars=0` in both arms).
On those pages the fetch **changes** the frozen reply — it drops sheet-hidden
text (`tools/vis-fixtures/tier0-hides.html`: 16,942 → **16,820** chars) — while a
page that **escalates with a verdict hiding cannot repair** has the fetch refused
by the WKA163 gate, while a `block-shape` / `unresolved:placeholder` /
`unresolved:marker` escalation still pays it (pre-gate: 22 chars in both arms,
**+200.8 ms**).
Gating the fetch on the tier-0 verdict — **not** reordering it past extraction,
which would lose that sheet-hidden text — is **WKA163, landed** (rev 2 in
`crates/cdp/src/dispatch.rs`; rev 3 also fetches for `unresolved:marker`, because
deleting a hidden inline node splices its neighbours and can make a straddling
marker contiguous — `test wka163_fetch_gate_reasons`, case 5). The 13-site corpus
has **not** been re-run against either revision, so the per-site numbers above
stay pre-gate.

What survives from the older campaign is its *shape*: the fetched
cascade moves `tier0_chars` and the **pre-ready** reply (wiki 14,502 → 9,931 ch)
and is **inert on any post-ready extract** — because the text freeze only prefers
tier-0 when it is *longer* (`dispatch.rs if live_chars < st.tier0_chars`); on the
`2a7f19be` pin the feature is not in the build at all (flag a no-op).

**`VisStats.skip` values** (the `skip=` field of the `[WKA36] vis` debug line,
printed when `KYVELIX_VIS_DEBUG=1`; checked in this order):

| `skip=` | when |
|---|---|
| `disabled` | `KYVELIX_VIS_FETCH_CSS` is off, so no sheet is requested. |
| `block-visual` | `KYVELIX_BLOCK_VISUAL_RESOURCES=1` blocks visual subresources, so no sheet is requested. |
| `no-max` | `KYVELIX_VIS_CSS_MAX=0` or `KYVELIX_VIS_CSS_TIMEOUT_MS=0` leaves no fetch budget. |
| `small-doc` | The HTML is below `KYVELIX_NATIVE_FASTPATH_MIN` (16 KiB), where the tier-0 fast path does not run. |
| `same-org-over-cap` | More same-org sheets than `KYVELIX_VIS_CSS_MAX`, with `KYVELIX_VIS_CSS_PARTIAL` off. |
| `foreign-only` | Every screen sheet belongs to another operator; only same-org sheets are ever fetched. |
| `tier0-escalate` | The WKA163 gate refused the fetch because the tier-0 verdict is an escalation and hiding cannot help: the plan only removes text, so an already-insufficient page cannot become sufficient. |
| `foreign-sheets` | No plan is applied because the cascade is incomplete and other-operator sheets are present (partial off). |
| `incomplete-set` | No plan is applied because the fetched same-org set is short of the document's sheet set (partial off). |

The win is reachable through the CLI, and that is **measured, not asserted**:
**WKA53** (report on disk, `wka53-report.md`) made a tier-0-`skipped` target's
text authoritative (WKA59 fix queue: serve the tier-0 parse, not
`max(live, tier-0)`, when page JS was skipped) — `dispatch.rs`
`if st.skipped || live_chars < st.tier0_chars`, and the same in `Kyvelix.ready`.
wiki `Main_Page` through a `document.readyState`-polling CDP client — the late
path `kyvelix scrape` and every Playwright consumer take — **before**
(`6df45b06`) flag off **10,591** / flag `KYVELIX_VIS_FETCH_CSS=1` **10,591**
(inert; filtered tier-0 9,925) → **after** (`e4ad9b8c`) off **10,501** / on
**9,835** (tier0 9,835), and the **CLI arms agree** (off 10,501 / on 9,835,
`tier-0 text-first`, 478/728 ms). Recall on live pages: sephora **394 ch** (vs
**326** for the pre-fix skip), asos **1,569** (≥ its own tier-0 floor; the 0-ch
escalated result is gone), guardian `theguardian.com/international` **19,292**
(18,190 tier-0 floor held — never the 483-char wipe); vercel **2,193** /
nextjs **3,597** / HN **3,901** / example **917** byte-identical (WKA53 §2).
Caveats, in the report's own terms: single-run live-network numbers with content
drift (guardian was **19,411** on an earlier run); the wiki **absolutes** differ
from WKA59's artifact because the dom extraction changed between artifacts, so
only the on/off **pair** is comparable; the CLI arms agree but were **not
byte-diffed** (`skipped_tier0_is_authoritative` proves the CDP path, not a live
CLI byte-diff); **landed** = last-green base `6df45b06` + the 3 WKA59 hunks,
the 7 WKA55 **slice-eval** hunks are **not landed** (they compile, but
`plateau_probes = 0` → reverted; WKA64 owns the diagnosis). Trees: `build` green
on `e4ad9b8c` (26,945,992 B, 6 bins); `check` + `test / cdp` green on
`4a2b9f35`. **Off by default — re-affirmed as a decision, not a default**, by
WKA162's economics (WKA36 via WKA32 §4, `native_fastpath.rs`; ruling WKA59 §5,
kept WKA162; figure corrected WKA162).

### 3.3 Memory and boot (same artifact)

| metric | ours (QuickJS, extraction) | Chrome 131 | source |
|---|---|---|---|
| boot → CDP ready (median / p95) — **`dfe04d82`** | **176 / 180 ms** | **1,044 / 1,214 ms** | WKA98 §4 |
| blank tab RSS / PSS — **`dfe04d82`** | **12.5 MB / 5.5 MB** | 709.5 MB / 304.9 MB | WKA98 §4 |
| per-site peak PSS (13 sites) — **`dfe04d82`** | median **32 MB**, max **50 MB** (github) — range 23–50 MB | median **382 MB**, max 562 MB (bbc) | WKA98 §4 |
| per-site peak RSS — **`dfe04d82`** | median 37 MB, max 53 MB (github) | — | WKA98 §4 |
| 100 tabs (QuickJS, `data:` corpus, 2 GB budget) — **`dfe04d82`** | **9,324 kB·tab⁻¹** (922.8 MB final, VmHWM 929.6, **0 nav failures**, run alone) — ≈209 MB lighter than the pin-3 figure | — | WKA98 §4 |
| 100 tabs (JSC, same protocol) — **`dfe04d82`** | **1,293.8 MB** final, 14,050 kB·tab⁻¹, PASS | — | WKA98 §4 |
| boot → CDP ready (median) — *retained `2a7f19be`* | **175–295 ms** (WKA31 175, WKA38 295 at higher load; p95 376–377) | **1,197–1,282 ms** (p95 1,454–1,567) | WKA31 §3, WKA38 §4 |
| blank tab RSS / PSS — *retained* | **11.0 MB / 7.5 MB** | 665–668 MB / 260–262 MB | WKA31 §3, WKA38 §4 |
| per-site peak PSS (13 sites) — *retained* | median **31.8 MB**, max **49.3 MB** (github) | median **328 MB** | WKA38 §4 |
| per-site peak RSS — *retained* | median 35.7 MB, max 53.1 MB | — | WKA38 §4 |
| 100 tabs (QuickJS) — *retained `2a7f19be`* | **9,305 kB/tab** (920.7 MB total, 0 nav failures) — run alone, host load 8.97; same pin under load 22–32 measured **1,129.5 MB / 11,453 kB·tab⁻¹** (WKA50 §4) | — | WKA38 §4 |

Boot is host-load sensitive (24–341 ms across rounds; the frame gate shows the
same: 245–392 ms/realm up to load ≈9.7, 745–947 ms/realm under a loaded host —
WKA90, WKA96 §6); 176 ms is a mid-load figure, not a floor.

## 4. Text from "anywhere" — what was measured, not assumed

* **Lazy/scroll-revealed text: 0 characters on 18/18 real pages** (6 viewport
  scroll steps, `ref0 == ref1` to the byte). Scrolling is not the mechanism —
  the text behind "load more"/accordions is **click**-gated. Opt-in scroll
  reveal kept OFF (WKA32 §1, §3).
* **Click-gated text is real but concentrated** (WKA77). With
  `KYVELIX_REVEAL_CLICKS=1` (bounded click pass, default OFF): gov.uk
  `guidance/living-in-spain` **22,303 → 32,552 = +10,249 chars in 2 clicks**
  (+1,484 ms; it was a tier-0 skip the pass materialised); fixtures +206 / +223;
  amazon +1 in-engine (stopped by the budget; its second "safe" candidate wipes
  the page, which is why the reply is a `max()`); steam **0 in-engine** but
  **+10,607 in Chrome** (needs Steam's own bundle). Docs / wiki / gov-article /
  QA pages gained **0** — they ship their text server-side. Chrome-measured
  reference of the same pages: steam +10,607 in 2 clicks, amazon +519 on the
  first click. Full table: `docs/scrape-cli.md` §"Reveal clicks".
* **Same-origin iframe text: 0 extra characters on 15/18 real pages** (frames
  are ad/tracker shells), but **total where it exists** (a fixture frame's 284
  chars = 100 % of its text). Shipped ON with hard budgets; cross-origin frames
  are never fetched (WKA32 §2).
* **Payload text**: for pages with no visible text at all (bbc 0 chars,
  youtube 0 chars) `Kyvelix.extract.json` is the supported path — youtube
  1,893 chars / 86 items, bbc **14,308 / 267** (W714A §5; 14,140/267 on its
  addendum), re-verified **15,106 / 277** (W743A). `payload_text:true` +
  `json.payload_dominant` tell a client when to prefer it (WKA35 §2).

## 5. Operator interface

`kyvelix scrape` — one JSON object per URL (JSONL) + a summary line, one fresh
child engine per URL, per-host politeness, bounded retries with `Retry-After`,
**tunnelling proxied rotation** (WKA41), **full per-host sessions**
(cookies + `localStorage` + `sessionStorage` + IndexedDB, `--reset-session`,
WKA42; **cookie *replay* requires an artifact ≥ `9c0980cc`** — at or before PIN 3
`d277d213` cookies were stored and **0 replayed**; `getAllCookies` drops
`expires`/`sameSite` so a replayed cookie is a **session, `SameSite=Lax`** cookie
(name/path/`HttpOnly` kept); **`sessionStorage` is per-tab**, so `--per-host > 1`
does not union concurrent same-origin tabs — WKA93, WKA97), **crawl mode**
(`--follow/--depth/--max-pages/--max-frontier/--dedupe/
--allow-host/--deny-host/--same-path-prefix/--follow-selector`, WKA65),
**external challenge solvers** (`--solver-*`, default OFF, WKA74) and the
opt-in **click-reveal** env knobs (WKA77). Exit codes 0 ok / 1 errors / 2 usage /
3 blocked. Full flag/field table, per-task grouping and the provenance of every
number: **`docs/scrape-cli.md`**; task recipes: **`docs/operator-cookbook.md`**.

```bash
kyvelix scrape https://example.com https://news.ycombinator.com/ \
  --concurrency 4 --per-host 1 --delay-ms 250 --timeout-ms 20000 \
  --session-dir /var/lib/kyvelix/sessions --metrics-file run.json
```

Record fields that matter to a scraper: `text`, `text_len`, `payload_text`,
`json`, `t_first_text_ms`, `engine_reason` (`tier-0 text-first (no JS
executed)` vs `auto-selected`), `blocked`/`reason` (7 `waf:*` vendors +
`silent-block:200-empty` since WKA42/WKA60), `attempts`, `proxy`, and — from
crawl / solver / reveal runs — `depth`/`parent_url`/`skipped_links`,
`solver_used`/`solver_ms`/`solver_retry_skipped`, `reveal_clicks`.
Verified end-to-end on artifact `b71a1fda`: **12/12 captured, 0 errors, 0
blocked**, `t_first_text_ms` 72–1,358, peak RSS 35–118 MB; error arm 3 attempts
/ exit 1; block arm exit 3 with no retry (WKA39 §4). Durability on 2×1,000
production URLs: 875 ok / 125 blocked / **0 errors**, flat per-engine RSS
plateau 24–30 MB light / 45–48 MB heavy, 0 text drift, 0 orphans (WKA54).

## 6. Network identity (the part that is not de-scoped)

Field-for-field with Chrome 131.0.6778.204, captured on both sides with the
committed harness `crates/net/tests/identity/` (raw TCP ClientHello tee, H2
frame/HPACK capture, QUIC Initial decrypt validated against RFC 9001 §A.2):

* **TLS**: cipher order (16 incl. GREASE@0), extension set (16), groups
  `GREASE,11ec,001d,0017,0018`, sigalgs (8), versions `GREASE,0304,0303`, ALPN
  `h2,http/1.1`, **ALPS 17613:h2**, key_share `GREASE,11ec,001d`, session_id 32,
  GREASE first+last; **JA4 fresh+SNI `t13d1516h2_8daaf6152771_d8a2da3f94cd`**,
  no-SNI `t13i1515h2_…`, resumed `t13d1517h2_…_b6f405a00624` (WKA29 §2).
* **Per-connection permutation**: extension order is Fisher–Yates shuffled per
  handshake (`SSL_CTX_set_permute_extensions`) while the **set and JA4 stay
  fixed** — measured 6/6 fresh + 8/8 resumed distinct orders on Chrome, and our
  gate asserts ≥11 distinct orders over 12 fresh ClientHellos (WKA33 §1–§2).
* **H2**: SETTINGS `1=65536,2=0,4=6291456,6=262144` + 1 GREASE last,
  WINDOW_UPDATE 0:15663105, 0 PRIORITY frames, header order
  `:method,:authority,:scheme,:path,sec-ch-ua…,priority`, HEADERS priority
  exclusive/dep0/weight256 (only SETTINGS-ACK position differs — timing).
* **H1.1**: `Connection: keep-alive` emitted second (fixed in WKA29); header
  order matches all four Chrome request kinds.
* **QUIC/H3**: Chrome's 11 extensions, sigalgs + `0201`, Chrome's transport
  parameter set, ALPS 17613:h3, **JA4 `t13d0311h3_55b375c5d22e_653d80c3fe9d`**,
  Initial 1230 B / DCID 8 / SCID 0 / token 0.
* **Reduced UA**: every surface a server or page can read carries
  `Chrome/131.0.0.0` (raw wire UA, `requestWillBeSent`, `Browser.getVersion`,
  `navigator.userAgent`/`appVersion`); the full version
  (`131.0.6778.204`/`.33`) appears only in `getHighEntropyValues`
  (`fullVersionList`/`uaFullVersion`), exactly as Chrome does (WKA33 §3).
* **UA-CH completeness (WKA56)**: `navigator.userAgentData` is a real
  `NavigatorUAData` interface object, not a value bag — `brands`/`mobile`/
  `platform` are enumerable prototype getters, `getHighEntropyValues` (length 1)
  / `toJSON` (length 0) live on the prototype, `new NavigatorUAData()` and
  detached getters throw Chrome's messages, answers the 11 Chrome HE hints in
  Chrome's alphabetical order, returns a fresh frozen `brands` per read, and
  carries a per-persona `platformVersion` (`15.0.0` win11 / `15.3.0` macOS /
  `6.8.0` linux / `14.0.0` android). Measured against headless Chrome
  `131.0.6778.204` with one probe: **37 fields → 35 MATCH / 2
  persona-intended** (`platformVersion` pins an Ubuntu-24.04 kernel while the
  host runs `7.0.0`; the UA stays reduced `Chrome/131.0.0.0`); QJS and JSC live
  captures are byte-identical. fp lint rules **52 → 55** (UA-09/10/11). Linting
  is now build-free via the `kyvelix-fp-lint` bin — which is **not in the
  release manifest yet** (open item, WKA56 §4).

**Gates that pin it** (so it cannot silently rot): `crates/net/tests/wka29_identity_gate.rs`
(4 tests — TLS, H2, H1, H3 — pinning every field above against the committed
Chrome reference, random-by-design values pinned as *shapes*),
`live_client_hello_ja4_matches_chrome131`, `boringssl/tests/extension_permutation.rs`
(4 tests incl. a permutation-off control), the `ja4-gate` (source-only since
the BoringSSL swap; last direct PASS W606A), and the fingerprint probe gate
**14/14 PASS** (canvas/WebGL identity, QJS==JSC across personas, iframe parity,
`__ky*` leak = 0, `document.all`, margin 8px) — WKA21 §7, WKA24 §4, WKA32 §4,
WKA34 §5, WKA35 §5.

### 6.1 WAF classification — behavioural, not identity (WKA43/WKA44/WKA60)

The engine **classifies** a WAF block; it does not solve a challenge.
`crates/testkit/src/waf.rs` names **seven vendors** from independent evidence
classes (cookie prefix, header marker, challenge script, DOM token, text phrase,
body marker, URL):

| vendor | key markers |
|---|---|
| `cloudflare-challenge` | `cf_chl_*`, `cf-mitigated: challenge`, `/cdn-cgi/challenge-platform/`, `cf-chl-widget` |
| `datadome` | `dd_cookie_test`, `x-dd-b`, `captcha-delivery.com` |
| `px` | `pxcts`, `x-px-block`, `px-captcha` |
| `akamai` | `_abck_chl`, `akamai-challenge`, `sec-cpt`, "Reference #18" |
| `aws-waf` | `x-amzn-waf-action`, `challenge.js`, `aws-waf-captcha` |
| `imperva` | `x-cdn: incapsula`, `_incapsula_resource`, "incapsula incident id" |
| `alibaba-x5sec` | `x5secdata`, `_____tmd_____`, `punish?x5secdata`, `rgv587`, "click to feedback" |

Detection rule: a vendor-unique phrase on a shell (≤4000 visible chars, ≤10
links) **or** ≥2 independent classes **or** a challenge widget on a widget-only
page **or** a challenge script on a 0-text page. Telemetry (`__cf_bm`, `_px3`,
`_abck`, `visid_incap_`, `aplus`, …) is declared and **never decisive** — one
class never blocks a content page (WKA43).

**Silent block — HTTP 200 with 0 text.** Alibaba `x5sec` serves a challenge shell
as `200` with an essentially empty body (inline `<head>` script, `rgv587`, 0
text), so a status check misses it. `waf::silent_block` (CLI
`finalize_verdict`/`classify_final`) applies a **`silent-block:200-empty`**
verdict **once, post-deadline** (never mid-hydration, so a hydrating SPA shell
keeps waiting): `status==200 && text≤40` and (captcha/challenge widget **or**
0 text + ≥1 script + no links/headings **or** ≥3 scripts + no links/headings)
(WKA60). Negatives asserted not flagged: "no results found" pages,
`example.com`-shaped pages, real articles that also carry a challenge script.

**Why this is a policy result, not an identity defect.** Same host/minute: on the
8 mapped WAF hosts a fresh headless Chrome was itself challenged on 5 (npmjs,
community.cloudflare.com, apnews, etsy, aliexpress) and on 3 (nowsecure,
sephora, asos) it was refused while we were served content — measured on
2026-12-25 (WKA52 §5). WKA44, on an earlier pin (`d64899de`), measured the
opposite direction on nowsecure and sephora (Chrome 200 with the same content;
only `curl` received Akamai "Access Denied"), so the direction is host- and
hour-dependent, **not a capability claim**. What is stable across both reports:
the block is policy + fresh-profile behaviour, not our TLS/JS identity, and
DataDome/Cloudflare 403 both arms. **This supersedes the earlier framing** ("we
get real content … where Chrome gets 403 / Access Denied", WKA44+WKA52 as
cited in WKA61) — WKA69 F6: the cited WKA44 report says the opposite on an
earlier pin. The first-hit challenge is fresh-profile **policy** plus
**behaviour**, not our TLS/JS identity (which is Chrome-identical, §6). The one
class we do **not** solve is the interactive challenge (Cloudflare managed /
Turnstile — npmjs `cType:'managed'`); we classify and report it (`blocked`,
`reason`, exit 3) rather than defeat it.

**The one escape hatch is external and opt-in (default OFF).** `kyvelix scrape`
can hand a `waf:*` / `silent-block:200-empty` URL to a solver the **operator**
runs (`--solver-cmd`, WKA74); a patched-Firefox solver (Camoucat) is mostly not
challenged at all and its document is then extracted by our own pipeline
(measured: npmjs 403/260 chars → **200 / 1,259 chars**, 3/3, ~9.5 s per solve —
WKA82). DataDome stays unsolved and is reported as such. Because the winning
solver is a different browser family, the cross-family cookie retry is skipped
(`solver_retry_skipped:"family-mismatch"`) and provenance is `solver:html`.
Details: `docs/scrape-cli.md` §"External challenge solvers",
`docs/operator-cookbook.md` §3.

## 7. Limitations — honestly

1. **Over-inclusion is the text-fidelity defect, not under-extraction — and the
   biggest remaining *product* gap is the static-page TTE floor, not text.**
   Because extraction mode fetches no stylesheets we keep CSS-hidden menus;
   **measured on `dfe04d82`: wiki precision 0.927 (was 0.635) and github 0.608
   (was 0.475)** — the defect is largely repaired, and the residual is ~10 % of
   our wiki text (4,645 hidden ch) plus 4,126 ch on github (WKA98 §3).
   **Corrections that travel with this item (WKA161/WKA162/WKA164):** the
   "vercel 3.24× / median Jaccard 0.848 / 6-of-13 equivalent" reading is a
   **reference artefact** (`content-visibility:auto` reports `innerText === ''`
   while Chrome paints it) — against the specified `getComputedStyle` walk the
   ratios are **vercel 0.84×, github 1.32×, mdn 0.90×, react 0.98×,
   usa.gov 1.08×, example/HN 1.00×**; **no dedupe shipped and none is needed**
   (repeats = 29 words over 7 sites, 0 on vercel, every one also shown by
   Chrome); the named residuals are **github 219 w**, which are **post-load text**
   (the repo listing ships `Skeleton` placeholders in its commit cells and the
   subjects arrive from a deferred request — measured 2026-12-31, see §3.2; the
   same-org CDN is admitted by **WKA163**, but it is not what hides them) and
   **usa.gov 34 w** behind a **JS-set `hidden`**
   (tier-0-unreachable ⇒ limitation). `KYVELIX_VIS_FETCH_CSS=1` recovers the
   **pre-ready** reply only (wiki `tier0_chars` 14,502 → 9,931), is inert on any
   post-ready extract, and is a no-op on the `2a7f19be` pin; **its "+335 ms /
   0.68→0.97" figure does not reproduce on candidate `80322eba…` (0.85→0.88 for
   +235 ms)** and
   it **stays off by default by decision** (WKA162 economics in §3.2; WKA59
   ruling). **The gap that outranks text is the static-page floor:**
   `example` elapsed **1.85×** and `lite.cnn` **1.77×** Chrome on trivial static
   pages (§3), both CI-proven.
   The CLI-path win is **verified** (WKA53,
   report on disk): through a `readyState`-polling CDP client wiki's on/off pair
   went **10,591 / 10,591** (inert, on `6df45b06`) → **10,501 / 9,835** (on
   `e4ad9b8c`), and the CLI arms agree (10,501 / 9,835); sephora **394** ch, asos
   **1,569**, guardian **19,292** with the 18,190 tier-0 floor held. Caveats:
   single-run live numbers with drift, wiki absolutes not comparable across
   artifacts (only the on/off pair), CLI arms agree but were not byte-diffed.
2. **Click-gated content needs an opt-in pass, and it is not free (default
   OFF).** `KYVELIX_REVEAL_CLICKS=1` clicks up to 5 bounded expanders
   (hard cap 12, 3000 ms) and re-extracts; it recovers storefront/disclosure
   text (gov.uk +10,249 chars, steam +10,607 **in Chrome only**) and buys
   **0** on docs/wiki/gov-article/QA pages, at the cost of the whole page-JS
   path (+1.5–3.1 s measured). A per-site click recipe still does not exist,
   and inline `onclick=` handlers are not wired on the native-DOM IDL path
   (WKA77 §4).
3. **Cross-origin iframes are never fetched** (product rule: no cross-origin
   subrequest merely to read text) ⇒ their text is always missing. Same-origin
   is included; `about:blank` frames filled by `document.write` exist only
   inside a JS realm and stay out (w3schools tryit).
4. **Cross-origin CDN CSS defeats the visibility plan.** A document whose whole
   screen cascade is not same-origin (github `githubassets.com`, bbc
   `bbci.co.uk`) gets **no** external rules — complete-set-or-nothing, because a
   partial plan hides text a later sheet re-shows (mdn cost 0.27 recall).
5. **WAF challenges remain.** 403 / `challenge-dom` / `captcha-dom` /
   title-/text-keyword interstitials are classified (`blocked`, `reason`, exit
   3) rather than solved; Amazon `/s?k=` is a known soft block (ALPS codepoint
   0x4469 vs Chrome 0x44cd, nav-head `sec-ch-ua` missing — cdp/boringssl-owned).
   Solving a challenge is not a capability the engine claims on its own: the
   optional, operator-run solver lane (§6.1, default OFF) recovers the
   Cloudflare-managed class when a different-family browser simply is not
   challenged, and **DataDome remains unsolved** (etsy stays `403` /
   `waf:datadome` / 43 chars even with a solver call spent — WKA82). The
   **silent-block blindness is closed** (WKA42/WKA60): an HTTP `200` with 0
   readable text is now classified `silent-block:200-empty` — in the CLI
   (`scrape/waf.rs`) as well as testkit — once, post-deadline. Only the
   *interactive* challenge (Cloudflare managed / Turnstile) stays open to the
   engine.
6. **Session persistence covers cookies, localStorage, sessionStorage and
   IndexedDB — mechanics closed by WKA42; cookie *replay* fixed only from
   `9c0980cc` (WKA93).** `kyvelix scrape --session-dir` exports
   `KYVELIX_STORAGE_DIR` for localStorage (`stor::LocalStorage` writes
   `<origin>.json`, loaded at the next boot), restores IndexedDB through
   `stor::idb` (`put_record`/`export_records` + a CLI `indexedDB` bridge — the
   page-JS `indexedDB` object is still a cdp-owned presence stub and CDP
   `IndexedDB.*` is read-only), and captures/restores sessionStorage through CDP
   `DOMStorage` **before** `Page.navigate`; `--reset-session` deletes the tree.
   Proof is a three-process test: run 2 sees `ls=from-r1;ss=ss-r1` +
   `idb={"n":42}` at load time; after `--reset-session`, `null`. It is per-host
   files on disk `<session-dir>/<host>/…`, not one portable archive.
   **The cookie half was a no-op until WKA93:** `Network.setCookies` ran at
   *browser* level before `Target.createTarget`, so the jar the navigation reads
   stayed empty — PIN 3 `d277d213` stored **18** and replayed **0** (independently
   re-proven by WKA97 against the `Cookie` header the *server* received: 0/17 and
   0/18). From `9c0980cc`: **17/17 and 18/18 replayed** (HttpOnly + `Path=/sub`
   intact), localStorage **5/5** and IDB **1/1** under `--concurrency 4
   --per-host 2`, `--reset-session` clean on both artifacts; WKA93's WKA54 arm
   went 198/200 → **200/200**. Three qualifiers: (i) replay needs an artifact
   **≥ `9c0980cc`** (PIN 3 and older: store ok, replay none); (ii)
   `Network.getAllCookies` drops `expires`/`sameSite`, so a persisted cookie
   replays as a **session, `SameSite=Lax`** cookie — name, path and `HttpOnly`
   are kept and the server still receives it; (iii) `sessionStorage` is
   **per-tab**, so with `--per-host > 1` the per-host file holds one tab's view
   and concurrent same-origin captures do not union keys (3/5 observed,
   scheduling-dependent, both artifacts); sequential continuity is exact. Cookies
   are keyed **per host**, localStorage/IDB **per origin** (a different port on
   the same host shares cookies but not localStorage/IDB). Cite WKA93/WKA97, not
   WKA54's "199/200 persisted", as a replay figure.
7. **`status` is the main-document HTTP status — the `status:0` blindness is
   closed (WKA42).** The CLI used to stop at a fixed 150 ms post-response quiet
   window and drop `Network.responseReceived` on slow https/h2 documents; it now
   waits for the main-document response (≤2 s, 250 ms slices, early exit on
   `load`/`DOMContentLoaded`/document `loadingFailed`) and reports the real
   code — a 400 ms-TTFB fixture reports `status:200`, and a tier-0 skip reports
   its actual status. `status:0` now means **no document response at all**,
   always paired with `error` and exit 1. (`docs/scrape-cli.md`'s Notes section
   predates this fix.)
8. **A JSC memory floor exists.** JSC is bounded but not flat (~600 MB floor by
   cycle 100, then 0.3–0.45 MB/cyc in a 620–750 MB band; grafana-play peak
   1.71–1.73 GB because an abandoned main realm is not recycled). QuickJS
   plateaus and is the default for scale (W740A, W743A). Use `--max-rss-mb` /
   `systemd-run -p MemoryMax=4G` as a guard.
9. **The engine is not a browser any more.** No paint/font/canvas product path;
   Playwright/Puppeteer visual flows are unsupported. Puppeteer gate is 34/35
   (default and extraction+JSC) and **29/35 extraction+QuickJS on the `2a7f19be`
   pin (`document.$` helpers) — fixed off-pin to 34/35 by WKA86** (CDP
   `subtype:"node"` for nodeType 1..=12; the six failures were one cause) **and
   35/35 in all three arms on pin-#4 candidate `88b5dd4c`** after WKA94 gave
   `Runtime.getProperties` real objectId enumeration (WKA96 §7). Not yet on an
   accepted pin, documented, not a scraping blocker.
10. **Two escalated sites still pay page JS** (example, github — **0.27× / 0.32×**
    on `dfe04d82` (0.31× / 0.39× on the pivot artifact) are wins, but github's
    **1,525 ms** is its own hydration), and **QuickJS is an
    interpreter**, so JS-heavy SPA/SSR pages are routed to JSC by
    `KYVELIX_HEAVY_JS` rather than made fast.

## 8. Where each claim comes from (verify, don't trust)

| claim | artifact / source |
|---|---|
| pipeline, gate thresholds, knobs + defaults | `crates/cdp/src/native_fastpath.rs` (this tree) |
| **time-to-text, fidelity, RAM/boot, soak — current** | **`wka98-report.md` → `RELEASE-BENCH-dfe04d82.md`** (artifact `dfe04d82`, full-test green 20/20) |
| time-to-text, fidelity, RAM/boot, soak — retained pivot campaign | `wka38-report.md` → `RELEASE-TEXT-2a7f19be-v2.md`, data `wka38-summary.json` / `wka38-fidelity.json` |
| Verifiable pin (accepted) | `/mnt/sharedata/kybro-ci-artifacts/d277d213…/` (PIN 3): `sha256sum -c SHA256SUMS` → 8/8 OK, `source-commit.txt` = pin, `./kyvelix --version` → `kyvelix 0.1.0` |
| pin-#4 candidate (cut, **pending acceptance**) | `wka96-report.md`; artifact `88b5dd4c…` |
| session replay defect + fix / independent proof | `wka93-report.md`, `wka97-report.md`, `wka97-session-proof.md` |
| puppeteer extraction+QuickJS 29→34/35 (node subtype) | `wka86-report.md` |
| durability as a gate (1,000-URL slope) | `wka88-report.md` |
| frame "tight" = diagnostic, default 9000/400 is the gate | `wka90-report.md` |
| tier-0 gate design + plateau floor | `wka27-report.md` |
| iframe merge, lazy reveal (negative result) | `wka32-report.md` |
| payload sufficiency + RSC stream parse | `wka35-report.md`, `crates/cdp/src/ssr_json.rs` |
| text freeze (Pages-Router wipe) | `wka34-report.md` |
| network identity + drift gate | `wka29-report.md`, `wka33-report.md` |
| `kyvelix scrape` surface | `wka39-report.md`, `docs/scrape-cli.md` |
| crawl mode (frontier, skip reasons, `stopped`) | `wka65-report.md` |
| solver integration + which free backend works | `wka74-report.md`, `wka75-solver-eval.md`, `wka76-solver-proof.md`, `wka82-solver-cli-proof.md` |
| click-gated text (opt-in reveal pass, measured gain) | `wka77-report.md` |
| proxy tunnelling (CONNECT / TLS-in-TLS) + rotation | `wka41-report.md` |
| 1,000-URL durability (plateau, no leaks, no drift) | `wka54-report.md`, `wka54-durability.md` |
| 7 shipped bins incl. `kyvelix-fp-lint` (55 rules) | `wka68-report.md` |
| frame-realm gate calibration (derived tight total) | `wka79-report.md`, `crates/testkit/README.md` §[3] |
| fingerprint 14/14, W434 0 violations, hydration 8/8 | WKA21 §7, WKA24 §4, WKA32 §4, WKA34 §5, WKA35 §5 |
| WAF vendor names + silent-block rule | `crates/testkit/src/waf.rs`, WKA43, WKA44, WKA60 |
| session persistence / `status` / `/json/version` UA | `wka42-report.md` (WKA42); replay correction `wka93-report.md` + `wka97-report.md` |
| UA-CH field table (37 fields) + lint rules | `wka56-report.md` (WKA56) |
| full WPT + `.dat` on the pivot pin (11 REG, caveated) | `wka46-report.md` (WKA46); re-check of the 3 "genuine" REGs `wka66-report.md` (WKA66 — 2 fixed, charSet-1/-2 = jsrt memory-guard artifact) |
| claim-by-claim verification of this document's numbers | `wka69-claims-audit.md` §1–§3 (WKA69); corrections applied in WKA70 |
| WPT runner port guard (testkit) | `wka62-report.md` (WKA62) |
| `VIS_FETCH_CSS` scope ruling | WKA36 (measurement), WKA59 (condition X: pre-ready reply only); **figure corrected + opt-in re-affirmed** WKA162 (0.85→0.88 for +235 ms; empty value reads ON; skipped pages pay) |
| **vs-Chrome speed headline (`0.364×` TTE / `0.589×` elapsed), and the withdrawal of `0.19×`/`0.29×`/`13-of-13`** | `wka158-report.md`, `wka158-vs-chrome.md`; correction `wka160-report.md` |
| **vs-PIN-5 quiet-window range `0.695` [0.676, 0.720], publishable `≈0.69–0.79`** | `wka156-report.md` block (2) |
| **text-parity reference-artefact correction + no-dedupe decision + named residuals** | `wka161-report.md`, `wka164-report.md`; pin build `wka154-report.md` |
| per-site policy map (28 sites) | `docs/site-policy.md`, WKA52 |

## 9. Related documents

* **`docs/site-policy.md`** (WKA52) — the operational map: **28 sites** over 10
  classes (13 labels), **12 tier-0 skips / 3 payload / 13 escalate** (5 of the
  escalated are WAF blocks: aliexpress, etsy, apnews, npmjs,
  community.cloudflare.com); `t_first_text` **median 444 ms** (tier-0 group 365,
  escalated 944; range 75–2,012); per-class recommended policy
  (`default` / `payload-only` / `escalate` / `blocked-by-WAF`) and a ranked fix
  queue. Harness cross-validated against WKA38.
* **`docs/compat-matrix.md`** (WKA49 + WKA57) — platform matrix.
  `x86_64-unknown-linux-gnu` **SUPPORTED** (the release platform, GLIBC ≥ 2.35).
  `aarch64-unknown-linux-gnu` **builds** after the target-`nm`/`objcopy`
  symbol-prefix fix (WKA57; runs `51717971836` / `51723572080`: 24,465,008 /
  24,475,872 B, `qemu-aarch64 … --version` → `kyvelix 0.1.0`) — QuickJS-only,
  **not published**, no acceptance round. `x86_64-musl`, `windows`, `darwin`
  **UNSUPPORTED**, each with its exact blocker named (no musl C++ compiler / no
  SDK on Linux).
* **`docs/reproducible-builds.md`** (WKA40) — byte-reproducible release:
  **`REPRO OK`** on all six bins, **`SHA256SUMS`** manifest (`sha256sum -c`
  clean), toolchain pinned **`1.100.1`**, `SOURCE_DATE_EPOCH` derived from the
  commit, absolute paths remapped to `/kyvelix` / `/cargo`.
* **`docs/scrape-cli.md`** (WKA39 + WKA41/42/60/65/74/77) — the `kyvelix scrape`
  flag/field reference grouped by task, block-reason table, crawl mode, solver
  flow and provenance fields, reveal-clicks, sessions/proxies as they actually
  behave, worked examples, exit codes, and the provenance of every figure.
* **`docs/operator-cookbook.md`** (WKA87) — task recipes with measured numbers:
  1,000-URL durability, polite crawling, Cloudflare + a free solver, proxy
  rotation, sessions, reveal-clicks, clean text, and artifact verification.
